//! Both cases call shipping settle_step. Legacy injects the former group
//! reset only in this test driver. Next has no test-side selector.
use super::{Stills, WorkStage, readback};
use super::super::{
    AdmissionBoundary, FrameHistory, Interval, MonitorCapture, NativeFrame, Step,
    scheduling_tests::command_fixture, settle::QUIET_US,
    slot::{DropReason, Public, Role, Selected, SlotOutcome, State, Trigger},
    still_rows::StillJournal,
};
use super::super::super::{context::FramePolicy, controller::WorkerSession};
use crate::protocol::{AdmissionEpoch, FrameId, QpcTick, SessionTimeUs as Us};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode { Legacy, Next }
use Mode::{Legacy, Next};

struct Replay {
    mode: Mode,
    owner: Stills,
    journal: StillJournal,
    monitor: MonitorCapture,
    history: FrameHistory,
    interval: Interval,
    session: WorkerSession,
}

impl Replay {
    fn new(mode: Mode) -> Self {
        let (monitor, history) = command_fixture();
        let (mut lanes, journal) = StillJournal::new(1, Default::default());
        let (_, owner) = Stills::new(lanes.remove(0), Default::default());
        let interval = Interval { geometry: monitor.geometry.id, admission: AdmissionEpoch(1),
            capture: monitor.capture_epoch, elevated: false };
        Self { mode, owner, journal, monitor, history, interval,
            session: WorkerSession::still_fixture(std::env::temp_dir()) }
    }

    fn action(&mut self, at: i64) {
        let mut slot = Public::new(Trigger::Settled, Role::Image, Us(at),
            self.interval.geometry, self.interval.admission, State::settling(Us(at)));
        slot.interval = Some(self.interval);
        self.owner.receipt = Us(at);
        self.owner.push_public(slot);
        self.journal.register_test_rows();
        self.press(at);
    }

    fn press(&mut self, at: i64) {
        if self.mode == Legacy {
            for slot in &mut self.owner.public {
                if matches!(slot.state, State::Settling(_)) { slot.state = State::settling(Us(at)); }
            }
        }
    }

    fn frame(&mut self, at: i64, score: f64) -> FrameId {
        let mut meta = readback::fixture_pixels(self.history.records.len() as u64 + 1).metadata;
        meta.admission = self.interval.admission;
        meta.source_t_us = Us(at);
        meta.recv_t_us = Us(at);
        let id = meta.id;
        let mut row = NativeFrame::record(meta.into());
        row.sampled_revision = Some(id.sequence.0);
        row.change = Some(score);
        self.history.records.push_back(row);
        self.poll(at, at + 1);
        id
    }

    fn poll(&mut self, now: i64, before: i64) {
        let policy = FramePolicy::default().still_snapshot();
        let step = Step { history: &self.history, mode: &self.monitor, policy: &policy,
            config: self.session.config(), admission: self.interval.admission, now: Us(now) };
        self.owner.settle_step(step, Some(self.interval), Some(Us(before)));
    }

    fn chosen(&self, n: usize) -> Option<u64> {
        match &self.owner.public[n].state {
            State::Selected(Selected::Retained(id)) => Some(id.sequence.0),
            _ => None,
        }
    }

    fn boundary(&mut self, at: i64, stop: bool) {
        let cut = AdmissionBoundary { epoch: self.interval.admission, qpc: QpcTick(at), time: Us(at) };
        self.owner.finish_boundary(cut, cut, &self.history, &self.monitor, stop, true);
    }
}

#[test]
fn r17_settled_compare_continuous() {
    for mode in [Legacy, Next] {
        let mut r = Replay::new(mode);
        for n in 0..110 {
            let at = 1 + n * 100_000;
            r.action(at);
            r.frame(at + 10_000, 0.0);
        }
        let during = r.owner.public.iter().filter(|s| s.settled_confirmed_t_us.is_some()).count();
        assert_eq!(during, if mode == Legacy { 0 } else { 105 });
        r.poll(11_410_001, 11_410_002);
        let mut expired = 0;
        for n in 0..110 {
            if mode == Legacy && n < 15 {
                assert!(matches!(r.owner.public[n].state, State::Done(SlotOutcome::Dropped {
                    reason: DropReason::SettledDeadline })));
                expired += 1;
            } else {
                assert_eq!(r.chosen(n), Some(if mode == Legacy { 110 } else { n as u64 + 1 }));
            }
        }
        eprintln!("PERF_LAST phase=settled_compare case=continuous mode={mode:?} during={during} expired={expired} selected={}", 110-expired);
    }
}

#[test]
fn r17_settled_compare_visual_threshold() {
    for mode in [Legacy, Next] {
        for score in [0.001999, 0.002, 0.05] {
            let mut r = Replay::new(mode);
            r.action(5);
            r.frame(10, 0.0);
            r.action(100_000);
            r.frame(120_000, 0.0);
            r.frame(490_000, score);
            for t in [500_010, 620_000, 989_999] { r.poll(t, t+1); }
            if score >= 0.002 {
                assert!(r.owner.public.iter().all(|s| matches!(s.state, State::Settling(_))));
                r.poll(990_000, 990_001);
                assert_eq!((r.chosen(0), r.chosen(1)), (Some(3), Some(3)));
            } else {
                assert_eq!(r.chosen(0), Some(if mode == Legacy { 2 } else { 1 }));
                assert_eq!(r.chosen(1), Some(2));
            }
            eprintln!("PERF_LAST phase=settled_compare case=visual mode={mode:?} score={score} frames={:?}", (r.chosen(0),r.chosen(1)));
        }
    }
}

#[test]
fn r17_settled_compare_edges_and_deadline() {
    for mode in [Legacy, Next] {
        let mut r = Replay::new(mode);
        r.action(100);
        r.frame(100, 0.0);
        r.frame(101, 0.0);
        r.poll(500_100, 500_102);
        assert!(matches!(r.owner.public[0].state, State::Settling(_)));
        r.poll(500_101, 500_101);
        assert!(matches!(r.owner.public[0].state, State::Settling(_)));
        r.poll(500_101, 500_102);
        assert_eq!(r.chosen(0), Some(2));
        let mut r = Replay::new(mode);
        r.action(1);
        r.action(2);
        r.frame(9_500_001, 0.0);
        r.poll(10_000_001, 10_000_002);
        assert!(matches!(r.owner.public[0].state, State::Done(SlotOutcome::Dropped {
            reason: DropReason::SettledDeadline })));
        assert_eq!(r.chosen(1), Some(1));
    }
}

#[test]
fn r17_settled_compare_cpu_pressure() {
    // All 25 Next jobs are selected inside one 500 ms interval. Model a
    // completed PNG or a stalled writer, using the real admission and stock.
    for mode in [Legacy, Next] {
        for stalled in [false, true] {
            let mut r = Replay::new(mode);
            let budget = std::rc::Rc::new(readback::Budget::default());
            let pool = readback::CpuBuffers::new(8*6*4).unwrap_or_else(|e| panic!("{e}"));
            for n in 1..=25 {
                let t = n * 10_000;
                r.action(t-1);
                let id = r.frame(t, 0.0);
                let mut pixels = readback::fixture_pixels_in(id.sequence.0, &pool, &budget);
                pixels.metadata.source_t_us = Us(t);
                pixels.metadata.recv_t_us = Us(t);
                r.owner.remember(pixels.metadata.clone().into());
                let selected = r.owner.select_next(&r.history, r.interval, Us(t-1));
                assert!(matches!(&selected, Selected::Retained(frame) if *frame == id));
                r.owner.public.push_back(Public::new(Trigger::Next, Role::Image, Us(t-1),
                    r.interval.geometry, r.interval.admission, State::Selected(selected)));
                r.owner.refresh_confirmation();
                r.owner.receive_copy(id, Ok(pixels));
                assert!(pool.used() <= readback::BURST_IMAGES);
                if !stalled {
                    let work = r.owner.copies.get_mut(&id).unwrap();
                    assert!(matches!(work.stage, WorkStage::Ready(_)));
                    work.stage = saved();
                }
            }
            assert_eq!(r.owner.copies.len(), 25);
            assert_eq!(pool.used(), if stalled { 20 } else { 0 });
            let peak = r.owner.counters.ram_peak;
            assert_eq!(peak, if stalled { 20 } else { 1 });
            let rejected = r.owner.counters.selected_rejected;
            assert_eq!(rejected, if stalled { 5 } else { 0 });
            // Release the writer. Only admitted frames can complete.
            for work in r.owner.copies.values_mut() {
                if matches!(work.stage, WorkStage::Ready(_)) { work.stage = saved(); }
            }
            assert_eq!(pool.used(), 0);
            for t in (510_000..=750_000).step_by(10_000) { r.poll(t, t+1); }
            r.owner.attach_shared_work(&Default::default());
            r.owner.advance_slots();
            let mut saved_count = 0;
            for (n, pair) in r.owner.public.iter().collect::<Vec<_>>().chunks_exact(2).enumerate() {
                let expected = !stalled || (mode == Next && n < 20);
                assert_eq!(matches!(pair[0].state, State::Done(SlotOutcome::Saved { .. })), expected);
                if !expected {
                    assert!(matches!(pair[0].state, State::Done(SlotOutcome::Dropped {
                        reason: DropReason::RetentionCapacity })));
                }
                assert_eq!(matches!(pair[1].state, State::Done(SlotOutcome::Saved { .. })), !stalled || n < 20);
                saved_count += usize::from(matches!(pair[0].state, State::Done(SlotOutcome::Saved { .. })));
            }
            assert_eq!(saved_count, match (mode, stalled) {
                (_, false) => 25, (Legacy, true) => 0, (Next, true) => 20,
            });
            eprintln!("PERF_LAST phase=settled_compare case=cpu mode={mode:?} stalled={stalled} peak={peak} rejected={rejected} settled_saved={saved_count}");
        }
    }
}

fn saved() -> WorkStage {
    WorkStage::Done { outcome: SlotOutcome::Saved { image: Some("images/shared.png".into()),
        deduplicated: false }, withdrawn: false }
}

#[test]
fn r17_settled_compare_group_packet() {
    for mode in [Legacy, Next] {
        let mut total = 0;
        for n in [25, 13, 32, 17, 15, 11] {
            let mut r = Replay::new(mode);
            for i in 0..n { r.action(100+i); }
            let id = r.frame(1000, 0.0);
            r.poll(501_000, 501_001);
            assert!(r.owner.public.iter().all(|s| matches!(s.state,
                State::Selected(Selected::Retained(frame)) if frame == id)));
            r.owner.remember(r.history.records[0].metadata.clone());
            assert_eq!(r.owner.copies.len(), 1);
            r.owner.copies.get_mut(&id).unwrap().stage = saved();
            r.owner.attach_shared_work(&Default::default());
            r.owner.advance_slots();
            r.owner.finish_rows();
            assert!(r.owner.public.is_empty());
            assert_eq!(r.owner.rows.updates().counts().depth, 1);
            let rows = r.journal.take_test_rows();
            assert_eq!(rows.len(), n as usize);
            for (index, row) in rows.iter().enumerate() {
                assert_eq!(row["trigger_t_us"], 100 + index as i64);
                assert_eq!(row["frame_obs_id"], 1);
                assert_eq!(row["settled_confirmed_t_us"], 501_000);
                assert_eq!(row["file"], "images/shared.png");
            }
            total += rows.len();
        }
        assert_eq!(total, 113);
        eprintln!("PERF_LAST phase=settled_compare case=group mode={mode:?} packets=6 rows={total}");
    }
}

#[test]
fn r17_stop_final_uses_pause_boundary() {
    for available in [true, false] {
        let mut r = Replay::new(Next);
        let frame = r.frame(153_620_674, 0.0);
        let pause = AdmissionBoundary { epoch: r.interval.admission, qpc: QpcTick(159_546_357), time: Us(159_546_357) };
        let stop = AdmissionBoundary { qpc: QpcTick(161_682_519), time: Us(161_682_519), ..pause };
        r.boundary(pause.time.0, false);
        r.owner.finish_boundary(pause, stop, &r.history, &r.monitor, true, available);
        let slot = r.owner.public.back().unwrap();
        assert!(matches!(slot.trigger, Trigger::Final));
        assert_eq!(slot.at, pause.time);
        assert_eq!(r.owner.receipt, stop.time);
        if available {
            assert!(matches!(&slot.state, State::Selected(Selected::Retained(id)) if *id == frame));
        } else {
            assert!(matches!(&slot.state, State::Done(SlotOutcome::Dropped {
                reason: DropReason::NoEligibleFinalFrameInCaptureEpoch
            })));
        }
    }
}

#[test]
fn r17_settled_compare_pause_resume_stop() {
    for mode in [Legacy, Next] {
        for stopping in [false, true] {
            for cut in [500_009, 500_010, 500_011] {
                let mut r = Replay::new(mode);
                r.action(1);
                r.frame(10, 0.0);
                if cut >= 500_010 { r.poll(500_010, 500_011); }
                r.boundary(cut, stopping);
                if cut > 500_010 {
                    assert_eq!(r.chosen(0), Some(1));
                } else {
                    assert!(matches!((stopping, &r.owner.public[0].state),
                        (true, State::Done(SlotOutcome::Dropped { reason: DropReason::StopBeforeSelection })) |
                        (false, State::Done(SlotOutcome::Dropped { reason: DropReason::PauseBeforeSelection }))));
                }
                if stopping {
                    assert!(matches!(r.owner.public.back().unwrap().trigger, Trigger::Final));
                    r.owner.expire_drain(true);
                    assert!(r.owner.public.iter().all(|s| matches!(s.state, State::Done(_))));
                    continue;
                }
                r.interval.admission = AdmissionEpoch(2);
                r.action(600_000);
                r.frame(600_001, 0.0);
                r.poll(1_100_000, 1_100_002);
                assert!(matches!(r.owner.public[1].state, State::Settling(_)));
                r.poll(1_100_001, 1_100_002);
                assert_eq!(r.chosen(1), Some(2));
                assert_eq!(r.chosen(0), (cut > 500_010).then_some(1));
                r.boundary(1_100_002, true);
                assert_eq!(r.chosen(1), Some(2));
            }
        }
        eprintln!("PERF_LAST phase=settled_compare case=boundary mode={mode:?} cuts=6");
    }
}

#[test]
fn r17_settled_compare_press_before_confirmation() {
    // Measured times of #1216 and the next press. The scores below are
    // synthetic: the recording does not contain GPU change scores.
    for mode in [Legacy, Next] {
        for changed in [false, true] {
            let mut r = Replay::new(mode);
            r.action(65_529_348);
            r.frame(65_669_315, 0.0);
            let press = 66_089_323;
            r.press(press);
            r.poll(press, press+1);
            r.frame(press+1, if changed { 0.002 } else { 0.0 });
            r.poll(66_169_315, 66_169_316);
            let early = r.chosen(0);
            assert_eq!(early, (mode == Next && !changed).then_some(1));
            r.poll(press+1+QUIET_US, press+2+QUIET_US);
            assert_eq!(r.chosen(0), Some(early.unwrap_or(2)));
            eprintln!("PERF_LAST phase=settled_compare case=press mode={mode:?} changed={changed} first_window={early:?} confirmed_us={}",
                r.owner.public[0].settled_confirmed_t_us.unwrap().0);
        }
    }
}

#[test]
fn r17_settled_compare_continuous_change() {
    for mode in [Legacy, Next] {
        let mut r = Replay::new(mode);
        r.action(1);
        for i in 1..=100 { r.frame(i*100_000, 0.003); }
        assert!(matches!(r.owner.public[0].state, State::Settling(_)));
        r.poll(10_000_001, 10_000_002);
        assert!(matches!(r.owner.public[0].state, State::Done(SlotOutcome::Dropped {
            reason: DropReason::SettledDeadline })));
        assert!(r.owner.public[0].settled_confirmed_t_us.is_none());
    }
}

#[test]
fn r17_settled_compare_shipping_openings() {
    use super::super::{Command, scheduling_tests::opening};
    use super::super::super::context::identity::WindowProcess;
    use crate::{capture::observation::ProvisionalInputKind, protocol::{
        Evidence, WindowId, ipc::{ForegroundAtReceipt, ProcessInstance},
    }};
    use std::num::NonZeroU32;

    let mut r = Replay::new(Next);
    let policy = FramePolicy::default();
    let window = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
        process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 } };
    let start = AdmissionBoundary { epoch: r.interval.admission, qpc: QpcTick(0), time: Us(0) };
    let _ = policy.publish(Some(window), Us(1), start, false);
    let snapshot = policy.still_snapshot();
    let first = r.frame(100, 0.0);
    let second = r.frame(200, 0.0);
    for row in &r.history.records {
        r.owner.remember(row.metadata.clone());
        r.owner.copies.get_mut(&row.metadata.id).unwrap().stage = saved();
    }
    let step = Step { history: &r.history, mode: &r.monitor, policy: &snapshot,
        config: r.session.config(), admission: r.interval.admission, now: Us(400) };
    // Two delayed releases and an intervening press. Both captures predate
    // both receipts, but the second capture alone follows the second release.
    for (offset, (kind, source)) in [(ProvisionalInputKind::Next, 90),
        (ProvisionalInputKind::PreAction, 130), (ProvisionalInputKind::Next, 150)].into_iter().enumerate() {
        let Command::Opening(mut item) = opening(kind, 1, 300 + offset as i64) else { unreachable!() };
        item.request.geometry = Evidence::Observed(r.monitor.geometry.id);
        item.request.foreground_at_receipt = Some(ForegroundAtReceipt {
            window: window.window, process: window.process, focus: None,
        });
        item.request.time.source_t_us = Some(Us(source));
        r.owner.select_action(item, step);
    }
    for (index, id) in [(0, first), (4, second)] {
        assert!(matches!(r.owner.public[index].state, State::Selected(Selected::Retained(f)) if f == id));
        assert_eq!(r.owner.public[index+1].state.candidate().unwrap().frame, id);
        assert_eq!(r.owner.public[index+1].at, r.owner.public[index].at);
        r.owner.retire(id);
        assert!(r.owner.copies.contains_key(&id));
    }
    assert_eq!(r.owner.copies.len(), 2);
    let clock = std::time::Instant::now();
    assert_eq!(r.owner.next_deadline(Us(400), clock), Some(clock + std::time::Duration::from_micros(499_700)));
    r.poll(500_100, 500_101);
    assert_eq!(r.chosen(1), Some(1));
    assert_eq!(r.chosen(5), None);
    assert_eq!(r.owner.next_deadline(Us(500_100), clock), Some(clock + std::time::Duration::from_micros(100)));
    r.poll(500_200, 500_201);
    assert_eq!(r.chosen(5), Some(2));
    r.owner.attach_shared_work(&Default::default());
    r.owner.advance_slots();
    for index in [0, 1, 4, 5] {
        assert!(matches!(r.owner.public[index].state, State::Done(SlotOutcome::Saved { .. })));
    }
}

#[test]
fn r17_settled_compare_shipping_late_batch() {
    let mut r = Replay::new(Next);
    r.action(5);
    r.frame(10, 0.0);
    // A visual change and a later action arrive before the next CPU pass.
    for (seq, t, score) in [(2, 20, 0.002), (3, 30, 0.0)] {
        let mut meta = readback::fixture_pixels(seq).metadata;
        meta.source_t_us = Us(t);
        meta.recv_t_us = Us(t);
        let mut row = NativeFrame::record(meta.into());
        row.change = Some(score);
        row.sampled_revision = Some(seq);
        r.history.records.push_back(row);
    }
    r.action(25);
    r.poll(500_020, 500_021);
    assert_eq!(r.chosen(0), Some(2));
    assert_eq!(r.owner.public[1].state.candidate().unwrap().frame.sequence.0, 3);
    r.poll(500_030, 500_031);
    assert_eq!(r.chosen(1), Some(3));
}

#[test]
fn r17_settled_compare_shipping_pending_score() {
    let mut r = Replay::new(Next);
    r.action(5);
    r.frame(10, 0.0);
    r.action(15);
    let mut meta = readback::fixture_pixels(2).metadata;
    meta.source_t_us = Us(20);
    meta.recv_t_us = Us(20);
    r.history.records.push_back(NativeFrame::record(meta.into()));
    r.poll(500_020, 500_021);
    assert_eq!(r.chosen(0), None);
    assert_eq!(r.chosen(1), Some(2));
    r.history.records[1].sampled_revision = Some(2);
    r.history.records[1].change = Some(0.0);
    r.poll(500_021, 500_022);
    assert_eq!(r.chosen(0), Some(1));
}
