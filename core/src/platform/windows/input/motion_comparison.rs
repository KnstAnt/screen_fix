//! Test-only receipt traces. Oracle indices never enter either candidate.
use super::{FramePolicy, Receipt, writer::input_timing};
use crate::{
    capture::input::{CorrelatedInput, Correlation, InputMatcher, InputStep,
        test_support::{collected, hook_key, hook_pointer, raw_key, raw_pointer}},
    package::revocation::timeline::Bounds,
    protocol::{AdmissionEpoch, ClockOrigin, Evidence, QpcFrequency, QpcTick, SessionTimeUs,
        SourceSequence, UnavailableReason, ipc::{InputSample, Producer}},
    session::AdmissionBoundary,
};
use std::num::NonZeroU64;

const W: i64 = 20_000;
const BASE: i64 = 100_000;

fn add(m: &mut InputMatcher, sample: InputSample, at: i64, seq: usize, epoch: u64) {
    add_staged(m,sample,at,seq,epoch, |_| {});
}

fn add_staged(m: &mut InputMatcher, sample: InputSample, at: i64, seq: usize, epoch: u64,
    stage: impl FnMut(crate::capture::input::ProvisionalInputChange)) {
    // Delay consumption independently from the producer timestamp.
    let r = Receipt {
        clock: ClockOrigin { origin_qpc: QpcTick(0),
            qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) },
        boundary: AdmissionBoundary { epoch: AdmissionEpoch(epoch), qpc: QpcTick(0), time: SessionTimeUs(0) },
        qpc: QpcTick(900_000), tick_anchor: None,
    };
    let mut packet = collected(sample, at, None);
    packet.receipt.sequence = SourceSequence(seq as u64 + 1);
    let timing = input_timing(r, packet.receipt.qpc, None)
        .unwrap_or_else(|error| panic!("input_timing failed at {at} us during {}", error.stage))
        .expect("synthetic receipt must be inside admission");
    assert_eq!(timing.time.recv_t_us, SessionTimeUs(at));
    assert_eq!(timing.time.source_t_us, None);
    let missing = UnavailableReason::NotObserved;
    m.push(packet, timing.epoch, timing.time, None, |_| None,
        |_| (Evidence::Unavailable(missing), Evidence::Unavailable(missing)),
        (Evidence::Unavailable(missing), Evidence::Unavailable(missing)), stage).unwrap();
}

fn drain(m: &mut InputMatcher, bound: i64) -> Vec<CorrelatedInput> {
    for p in Producer::ALL { m.progress(p, SessionTimeUs(bound)); }
    let mut rows = Vec::new();
    while let Some(step) = m.ready(SessionTimeUs(bound)) {
        let InputStep::Record(row) = step else { panic!("unexpected non-record") };
        if row.correlation == Correlation::Matched {
            let motion = row.slots().any(|s| matches!(s.packet.sample,
                InputSample::HookPointer(h) if h.message == 0x200));
            assert_eq!(matches!(row.first.packet.sample, InputSample::HookPointer(_)), motion);
        }
        rows.push(row);
    }
    assert!(rows.windows(2).all(|p| p[0].first.time.recv_t_us <= p[1].first.time.recv_t_us));
    rows
}

fn motion() -> InputSample {
    let mut raw = raw_pointer();
    raw.x = 1;
    InputSample::RawPointer(raw)
}

// Return the hook index assigned to each raw packet. Preserve distinct source
// sequences even when all packets in a buffered read have identical QPC.
fn current(raw: &[i64], hooks: &[i64], reverse: bool) -> Vec<Option<usize>> {
    let mut m = InputMatcher::new();
    for is_raw in [reverse, !reverse] {
        let times = if is_raw { raw } else { hooks };
        for (i, &t) in times.iter().enumerate() {
            add(&mut m, if is_raw { motion() } else { hook_pointer(0x200, 0) }, t, i, 1);
        }
    }
    let mut used = vec![false; raw.len()];
    let mut seen = vec![false; hooks.len()];
    let mut out = vec![None; raw.len()];
    for row in drain(&mut m, 900_000) {
        let mut h = None;
        for s in row.records() {
            if matches!(s.packet.sample, InputSample::HookPointer(_)) {
                let j = s.packet.receipt.sequence.0 as usize - 1;
                assert!(!seen[j] && h.replace(j).is_none());
                seen[j] = true;
            }
        }
        for s in row.records() {
            if matches!(s.packet.sample, InputSample::RawPointer(_)) {
                let i = s.packet.receipt.sequence.0 as usize - 1;
                assert!(!used[i]);
                used[i] = true;
                out[i] = h;
            }
        }
    }
    assert!(used.into_iter().chain(seen).all(|v| v));
    out
}

// Single-device, one continuity interval only. Intervals (prev_hook, hook]
// allow many raw packets. FIFO consumes at most one packet per hook.
fn compare(case: &str, hz: i64, raw: &[i64], hooks: &[i64], truth: &[Option<usize>]) {
    let actual = current(raw, hooks, false);
    assert_eq!(actual, current(raw, hooks, true));
    // Frozen D-7 A reference for a single uninterrupted device.
    let old: Vec<_> = raw.iter().map(|&r| hooks.iter().position(|&h| (h-r).abs() <= W)).collect();
    let intervals: Vec<_> = raw.iter().map(|&r| hooks.iter().position(|&h| h >= r && h-r <= W)).collect();
    let mut next = 0;
    let fifo: Vec<_> = raw.iter().map(|&r| {
        while next < hooks.len() && hooks[next] < r-W { next += 1; }
        if next == hooks.len() || hooks[next] > r+W { return None; }
        next += 1;
        Some(next-1)
    }).collect();
    for (mode, map) in [("old", old), ("current", actual), ("interval", intervals), ("fifo", fifo)] {
        assert_eq!(map.len(), truth.len());
        let (mut correct, mut wrong, mut missed, mut extra) = (0,0,0,0);
        let mut max_us = 0;
        for (i, (&got, &expected)) in map.iter().zip(truth).enumerate() {
            if let Some(j) = got {
                let distance = (hooks[j]-raw[i]).abs();
                assert!(distance <= W);
                max_us = max_us.max(distance);
            }
            match (got, expected) {
                (Some(a), Some(b)) if a == b => correct += 1,
                (Some(_), Some(_)) => wrong += 1,
                (Some(_), None) => extra += 1,
                (None, Some(_)) => missed += 1,
                (None, None) => {}
            }
        }
        if mode == "current" {
            assert_eq!((wrong, extra), (0,0), "{case} {hz}");
            if matches!(case, "raw_first" | "hook_first" | "equal") || case == "batch4" && hz != 125 {
                assert_eq!(correct, raw.len(), "{case} {hz}");
            }
            if case == "lost_hook" || case == "lost_raw" { assert_eq!(correct, 15); }
        }
        if case == "raw_first" && mode != "old" { assert_eq!(correct, raw.len()); }
        if case == "hook_first" && mode == "fifo" { assert_eq!(correct, raw.len()); }
        if case == "coalesced" && mode == "interval" { assert_eq!(correct, raw.len()); }
        eprintln!("PERF_LAST phase=motion_match case={case} hz={hz} mode={mode} raw={} hooks={} correct={correct} wrong={wrong} missed={missed} extra={extra} max_us={max_us}", raw.len(), hooks.len());
    }
}

#[test]
fn r17_motion_rates_and_delivery() {
    for hz in [125, 250, 500, 1000] {
        let period = 1_000_000 / hz;
        let h: Vec<_> = (0..64).map(|i| BASE+i*period).collect();
        let truth: Vec<_> = (0..h.len()).map(Some).collect();
        for (case, offset) in [("raw_first",-100), ("hook_first",100), ("equal",0)] {
            let raw: Vec<_> = h.iter().map(|&t| t+offset).collect();
            compare(case, hz, &raw, &h, &truth);
        }
        let batch: Vec<_> = (0..h.len()).map(|i| h[i | 3]+100).collect();
        compare("batch4", hz, &batch, &h, &truth);
    }
}

#[test]
fn r17_motion_missing_and_coalesced() {
    let h: Vec<_> = (0..16).map(|i| BASE+i*4_000).collect();
    let raw: Vec<_> = h.iter().map(|&t| t-100).collect();
    let mut fewer = h.clone();
    fewer.remove(5);
    let mut truth: Vec<_> = (0..h.len()).map(Some).collect();
    truth[5] = None;
    for i in 6..h.len() { truth[i] = Some(i-1); }
    compare("lost_hook", 250, &raw, &fewer, &truth);
    let mut fewer = raw.clone();
    fewer.remove(5);
    let truth: Vec<_> = (0..h.len()).filter(|&i| i != 5).map(Some).collect();
    compare("lost_raw", 250, &fewer, &h, &truth);
    let burst: Vec<_> = h.iter().flat_map(|&t| [t-3100,t-2100,t-1100,t-100]).collect();
    let truth: Vec<_> = (0..burst.len()).map(|i| Some(i/4)).collect();
    compare("coalesced", 1000, &burst, &h, &truth);
}

fn down(key: bool, raw: bool) -> InputSample {
    match (key, raw) {
        (true, true) => raw_key(65, 0x1e, 0),
        (true, false) => hook_key(65, 0x1e, 0),
        (false, true) => {
            let mut p = raw_pointer();
            p.button_flags = 1;
            InputSample::RawPointer(p)
        }
        (false, false) => hook_pointer(0x201, 0),
    }
}

#[test]
fn r17_motion_transition_receipt_and_ban() {
    // Probe the media ban with each time independently. This is not a
    // publication authorization or a replay of the entire input gate.
    let policy = FramePolicy::default();
    policy.fixture_foreground_change(SessionTimeUs(BASE));
    let view = policy.still_snapshot();
    let banned = |t| view.bans.prohibited(AdmissionEpoch(1), Bounds {
        earliest: SessionTimeUs(t), latest: SessionTimeUs(t) });
    for key in [false, true] {
        for (r, h) in [(BASE-1, BASE), (BASE, BASE-1), (BASE, BASE), (BASE+1, BASE)] {
            for raw_first in [false, true] {
                let mut m = InputMatcher::new();
                for raw in [raw_first, !raw_first] {
                    add(&mut m, down(key, raw), if raw { r } else { h }, 0, 1);
                }
                let rows = drain(&mut m, 900_000);
                assert_eq!(rows.len(), 1);
                let row = &rows[0];
                assert_eq!(row.correlation, Correlation::Matched);
                let first = row.first.time.recv_t_us.0;
                assert_eq!(first, r);
                assert_eq!(banned(first), first >= BASE);
                assert_eq!(banned(r), r >= BASE);
                assert_eq!(banned(h), h >= BASE);
                if raw_first {
                    eprintln!("PERF_LAST phase=motion_boundary key={key} raw={r} hook={h} first={first} report_banned={} raw_banned={} hook_banned={}", banned(first), banned(r), banned(h));
                }
            }
        }
    }
}

#[test]
fn r17_motion_click_progress() {
    // Exclusive producer coverage. Compare the same button with and without
    // a preceding motion. The bounds are simulated, not wall-clock latency.
    for moving in [false, true] {
        let mut m = InputMatcher::new();
        if moving {
            add(&mut m, hook_pointer(0x200, 0), BASE, 0, 1);
            add(&mut m, motion(), BASE+100, 0, 1);
        }
        add(&mut m, down(false, true), BASE+1_000, 1, 1);
        add(&mut m, down(false, false), BASE+1_100, 1, 1);
        let through = BASE+1_100;
        let earlier = drain(&mut m, through);
        assert_eq!(earlier.len(), moving as usize);
        if moving { assert_eq!(earlier[0].first.time.recv_t_us.0, BASE); }
        let rows = drain(&mut m, through+1);
        assert_eq!(rows.len(), 1);
        let click = rows.last().unwrap();
        assert_eq!(click.correlation, Correlation::Matched);
        assert_eq!(click.first.time.recv_t_us.0, BASE+1_000);
        eprintln!("PERF_LAST phase=motion_progress moving={moving} click_us={} ready_bound_us={} distance_us={}", BASE+1_000, through+1, through-BASE-999);
    }
}

#[test]
fn r17_motion_window_and_admission() {
    for dt in [-W-1, -W, W, W+1] {
        assert_eq!(current(&[BASE+dt], &[BASE], true), vec![(dt.abs() <= W).then_some(0)]);
    }
    for key in [true, false] {
        let mut m = InputMatcher::new();
        add(&mut m, down(key, true), BASE, 0, 1);
        add(&mut m, down(key, false), BASE+1, 0, 2);
        let rows = drain(&mut m, 900_000);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.records().count() == 1));
    }
}

#[test]
fn r17_motion_raw_after_click() {
    // Two physical movements, one before and one after a click. The second
    // raw packet is still inside the first hook's 20 ms window.
    let mut m = InputMatcher::new();
    add(&mut m, hook_pointer(0x200, 0), BASE, 0, 1);
    add(&mut m, motion(), BASE+100, 0, 1);
    add(&mut m, down(false, true), BASE+4_000, 1, 1);
    add(&mut m, down(false, false), BASE+4_100, 1, 1);
    add(&mut m, hook_pointer(0x200, 0), BASE+8_000, 2, 1);
    add(&mut m, motion(), BASE+8_100, 2, 1);
    let rows = drain(&mut m, 900_000);
    assert_eq!(rows.len(), 3);
    let click = rows[1].first.time.recv_t_us.0;
    assert_eq!(click, BASE+4_000);
    assert_eq!(rows[1].correlation, Correlation::Matched);
    let times = |i: usize| rows[i].slots().filter_map(|s| match s.packet.sample {
        InputSample::RawPointer(_) => Some(s.time.recv_t_us.0),
        _ => None,
    }).collect::<Vec<_>>();
    let (before, after) = (times(0), times(2));
    assert_eq!([before.as_slice(), after.as_slice()].concat(), [BASE+100, BASE+8_100]);
    let crossed = before.iter().filter(|&&t| t > click).count();
    eprintln!("PERF_LAST phase=motion_crossing click_us={click} before={before:?} after={after:?} crossed={crossed}");
    assert_eq!(crossed, 0);
    assert_eq!(before, [BASE+100]);
    assert_eq!(after, [BASE+8_100]);
}

#[test]
fn r17_motion_batch_ambiguity_and_reverse_losses() {
    // A homogeneous, simultaneous Raw Input burst can carry summed deltas.
    assert_eq!(current(&[BASE; 4], &[BASE+200], true), vec![Some(0); 4]);
    for reverse in [true, false] {
        let mut m = InputMatcher::new();
        for raw in [reverse, !reverse] {
            if raw {
                for i in 0..2 {
                    let mut packet = raw_pointer();
                    packet.device = Some(crate::protocol::DeviceId(i as u64 + 1));
                    packet.x = 1;
                    add(&mut m, InputSample::RawPointer(packet), BASE, i, 1);
                }
            } else {
                add(&mut m, hook_pointer(0x200, 0), BASE+100, 0, 1);
            }
        }
        let rows = drain(&mut m, 900_000);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.records().count() == 1 && row.correlation == Correlation::Ambiguous));
    }
    let h: Vec<_> = (0..16).map(|i| BASE+i*4000).collect();
    let raw: Vec<_> = h.iter().map(|&t| t+100).collect();
    for skip in [0,5,15] {
        let mut partial = raw.clone();
        partial.remove(skip);
        let truth: Vec<_> = (0..h.len()).filter(|&i| i != skip).map(Some).collect();
        compare("reverse_lost_raw", 250, &partial, &h, &truth);
        let mut partial = h.clone();
        partial.remove(skip);
        let truth: Vec<_> = (0..h.len()).map(|i| match i.cmp(&skip) {
            std::cmp::Ordering::Less => Some(i),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(i-1),
        }).collect();
        compare("reverse_lost_hook", 250, &raw, &partial, &truth);
    }
}

#[test]
fn r17_motion_reporting_order_and_wheel() {
    // The early hook must not move the key ahead of an intervening Raw click.
    let mut m = InputMatcher::new();
    add(&mut m, down(true, false), BASE, 0, 1);
    add(&mut m, down(false, true), BASE+100, 0, 1);
    add(&mut m, down(false, false), BASE+200, 0, 1);
    add(&mut m, down(true, true), BASE+300, 1, 1);
    let mut wheel = raw_pointer();
    wheel.button_flags = 0x400;
    wheel.button_data = 120;
    add(&mut m, hook_pointer(0x20a, 120 << 16), BASE+400, 1, 1);
    add(&mut m, InputSample::RawPointer(wheel), BASE+500, 2, 1);
    let rows = drain(&mut m, 900_000);
    assert!(rows.iter().all(|row| row.correlation == Correlation::Matched));
    let times: Vec<_> = rows.iter().map(|row| row.first.time.recv_t_us.0).collect();
    assert_eq!(times, [BASE+100, BASE+300, BASE+500]);
}

#[path = "motion_progressive.rs"]
mod progressive;

#[path = "input_wait.rs"]
mod input_wait;
