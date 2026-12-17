//! A/B projections for one local notice. No Win32 calls or collector required.
use super::*;
use super::super::{FramePolicy, defer_notice, tests::visit};
use crate::protocol::{AdmissionEpoch, MessageTickAnchor, MessageTickMs, QpcFrequency};
use std::num::NonZeroU64;

fn receipt(offset: i64) -> Receipt {
    let clock = ClockOrigin { origin_qpc: QpcTick(0),
        qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
    Receipt { clock, qpc: QpcTick(200_000),
        boundary: crate::session::AdmissionBoundary { epoch: AdmissionEpoch(1),
            qpc: QpcTick(0), time: crate::protocol::SessionTimeUs(0) },
        tick_anchor: Some(MessageTickAnchor { qpc: QpcTick(100_000 + offset),
            tick64_ms: 100, qpc_bracket_ticks: 0 }) }
}

fn elevated_visit(start: i64) -> Visit {
    let mut v = visit(1, 1, 7, start);
    let binding = VisitBinding { epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN,
        grant: NonZeroU64::MIN, witness_revision: 0, foreground: v.foreground.into(),
        focus_generation: v.generation, focus_revision: 0, resync_revision: NonZeroU64::MIN };
    let focus = FocusAtReceipt { window: v.foreground.window, thread: v.foreground.thread,
        keyboard_layout: 0, password_style: Some(false) };
    v.elevated = Some((binding, focus));
    v
}

fn notice(at: i64) -> Notice {
    Notice { event: EVENT_OBJECT_SHOW, window: WindowId(1), object: OBJID_WINDOW,
        thread: 1, timing: None, source_tick: Some(MessageTickMs(100)), receipt: QpcTick(at) }
}

#[test]
fn r17_winevent_deferred_timing() {
    let first = receipt(0);
    let refreshed = receipt(8_000);
    let n = Notice { event: windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
        ..notice(134_000) };
    let mut pending = VecDeque::new();
    defer_notice(&mut pending, super::super::pin_notice(n, first));
    let queued = pending.pop_front().unwrap();
    assert_eq!(queued.receipt, n.receipt);
    assert!(queued.timing.is_some());
    let wire = serde_json::to_value(queued).unwrap();
    assert!(wire.get("timing").is_none());
    assert_eq!(serde_json::from_value::<Notice>(wire).unwrap(), n);
    let timing = |queued: Notice, r| {
        let mut row = json!({});
        event_timing(&mut row, queued, r).unwrap();
        assert_eq!(row["tick_ms"], 100);
        assert_eq!(row["tick_uncertainty_us"], 16_000);
        assert_eq!(row["win_event_recv_t_us"], 134_000);
        assert!(row.get("source_t_us").is_none());
        row["late"].as_bool().unwrap()
    };
    assert!(timing(n, first));
    assert!(!timing(n, refreshed));
    assert!(timing(queued, refreshed));
    assert_eq!(notice_interval(queued, refreshed), notice_interval(n, first));
    let missing = super::super::pin_notice(n, Receipt { tick_anchor: None, ..first });
    assert!(notice_interval(missing, refreshed).is_none());
    // At exactly twice the uncertainty the notice is still on time.
    for (at, late) in [(132_000, false), (132_001, true)] {
        let mut row = json!({});
        event_timing(&mut row, notice(at), first).unwrap();
        assert_eq!(row["late"], late);
    }
    eprintln!("PERF_LAST phase=winevent_deferred initial_late=true refreshed_late=false pinned_late=true");
}

#[test]
fn r17_winevent_elevated_authorization() {
    let n = notice(120_000);
    let initial = receipt(0);
    let later = receipt(8_000);
    let pinned = super::super::pin_notice(n, initial);
    let allowed = |start, r| authorized_notice(n, elevated_visit(start), r, n.receipt);
    assert_eq!(notice_interval(n, initial), Some((QpcTick(83_999), QpcTick(116_001))));
    for (start, original, refreshed) in [(83_999, true, true), (84_000, false, true),
        (91_999, false, true), (92_000, false, false)] {
        assert_eq!(allowed(start, initial), original);
        assert_eq!(allowed(start, later), refreshed);
        assert_eq!(authorized_notice(pinned, elevated_visit(start), later, n.receipt), original);
    }
    let v = elevated_visit(80_000);
    assert!(!authorized_notice(n, v, initial, QpcTick(119_999)));
    assert!(authorized_notice(n, v, initial, QpcTick(120_000)));
    assert!(!authorized_notice(n, elevated_visit(120_001), initial, QpcTick(200_000)));
    assert!(!authorized_notice(notice(83_998), v, initial, QpcTick(120_000)));
    assert!(recent(initial.clock, n.receipt, QpcTick(369_999), NATIVE_BUDGET));
    assert!(!recent(initial.clock, n.receipt, QpcTick(370_000), NATIVE_BUDGET));
    eprintln!("PERF_LAST phase=winevent_visit start_us=84000 initial=false refreshed=true pinned=false");
}

#[test]
fn r17_winevent_unavailable_and_wrap() {
    let n = notice(120_000);
    let first = receipt(0);
    let v = elevated_visit(1);
    let missing = Receipt { tick_anchor: None, ..first };
    let ambiguous = Notice { source_tick: Some(MessageTickMs(100 + 0x8000_0000)), ..n };
    for (item, r) in [(n, missing), (Notice { source_tick: None, ..n }, first), (ambiguous, first)] {
        assert!(notice_interval(item, r).is_none());
        assert!(!authorized_notice(item, v, r, n.receipt));
        let mut row = json!({});
        event_timing(&mut row, item, r).unwrap();
        assert!(row["late"].is_null());
        assert!(row["source_t_us"].is_null());
        if item.source_tick.is_some() {
            assert_eq!(row["win_event_recv_t_us"], 120_000);
        } else { assert!(row.as_object().unwrap().is_empty()); }
    }
    let wrapped = Notice { source_tick: Some(MessageTickMs(u32::MAX)), ..n };
    let r = Receipt { tick_anchor: Some(MessageTickAnchor {
        qpc: QpcTick(103_000), tick64_ms: (1u64 << 32) + 2, qpc_bracket_ticks: 0 }), ..first };
    assert_eq!(notice_interval(wrapped, r), notice_interval(n, first));
    assert!(authorized_notice(wrapped, v, r, n.receipt));
}

#[test]
fn r17_winevent_invalidation_limits() {
    // Exercise the branch inputs of Context::elevated_invalidation, including
    // strict upper cutoff, clipping and merging. No live Context is started.
    let n = Notice { event: windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
        ..notice(120_000) };
    let classify = |item: Notice, r, after: QpcTick| {
        if item.receipt < after { return None; }
        let bounds = notice_interval(item, r);
        if bounds.is_some_and(|(_, hi)| hi < after) { return None; }
        Some(Invalidation::new(bounds.map_or(after, |(lo, _)| lo.min(item.receipt)), true))
    };
    let first = receipt(0);
    let second = receipt(8_000);
    assert!(classify(n, first, QpcTick(116_002)).is_none());
    assert!(matches!(classify(n, first, QpcTick(116_001)), Some(Invalidation::Foreground(QpcTick(83_999)))));
    assert!(matches!(classify(n, second, QpcTick(116_002)), Some(Invalidation::Foreground(QpcTick(91_999)))));
    assert!(classify(n, second, QpcTick(120_001)).is_none());
    assert!(classify(super::super::pin_notice(n, first), second, QpcTick(116_002)).is_none());
    let unknown = classify(Notice { source_tick: None, ..n }, first, QpcTick(90_000)).unwrap();
    assert!(matches!(unknown, Invalidation::Foreground(QpcTick(90_000))));
    let focus = Invalidation::Focus(QpcTick(88_000));
    for change in [focus.merge(unknown), unknown.merge(focus)] {
        assert!(matches!(change, Invalidation::Foreground(QpcTick(88_000))));
    }
    eprintln!("PERF_LAST phase=winevent_invalidation after_us=116002 initial=false refreshed=true");
}

#[test]
fn r17_winevent_preaction_cutoff_and_callback_cap() {
    use crate::protocol::SessionTimeUs;
    use crate::package::revocation::timeline::Bounds;
    let item = Notice { event: windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
        ..notice(105_000) };
    let compare = |item: Notice, r: Receipt| {
        let (lo, hi) = notice_interval(item, r)?;
        if lo > item.receipt { return None; }
        let clipped = hi.min(item.receipt);
        let policy = FramePolicy::default();
        policy.fixture_foreground_change(r.clock.time(lo).unwrap());
        let view = policy.still_snapshot();
        let epoch = r.boundary.epoch;
        let window = view.bans.preaction_window(epoch, SessionTimeUs(100_000)).unwrap();
        let allowed = |t| !view.bans.prohibited(epoch, Bounds {
            earliest: SessionTimeUs(t), latest: SessionTimeUs(t) });
        assert!(allowed(window.latest.0));
        assert!(!allowed(window.latest.0 + 1));
        Some((window.latest.0, clipped.0, allowed(88_000)))
    };
    assert_eq!(compare(item, receipt(0)), Some((83_998, 105_000, false)));
    assert_eq!(compare(item, receipt(8_000)), Some((91_998, 105_000, true)));
    assert_eq!(compare(item, receipt(22_000)), None);
    assert_eq!(compare(super::super::pin_notice(item, receipt(0)), receipt(8_000)),
        Some((83_998, 105_000, false)));
    eprintln!("PERF_LAST phase=winevent_preaction probe_us=88000 policy=false refreshed=true");
}

#[test]
fn r17_elevated_split_hook_receipt_boundary() {
    use super::super::{HookReceipt, VisitTimeline};
    let mut timeline = VisitTimeline::new();
    let clock = receipt(0).clock;
    for start in [100_000, 200_000] {
        let visit = elevated_visit(start);
        timeline.activate(visit);
        for delta in [-1, 0, 1, 15_999, 16_000, 16_001] {
            let result = timeline.hook_receipt(QpcTick(start + delta), clock);
            if delta <= 0 {
                assert!(matches!(result, HookReceipt::Unknown));
            } else {
                assert!(matches!(result, HookReceipt::Covered(v) if v.started_at == visit.started_at));
            }
        }
    }
}
