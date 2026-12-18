//! Settled stills: a settling slot takes the first frame of a run that
//! stayed quiet for `QUIET_US` after its trigger.


use crate::protocol::{FrameId, SessionTimeUs};

use super::super::{native::FrameHistory, still_time::Interval};
use super::{
    SETTLED_US, Step, Stills,
    slot::{DropReason, Selected, State},
};

pub(super) const QUIET_US: i64 = 500_000;
const CHANGE_LIMIT: f64 = 0.002;

/// Decision for one in-scope frame, independent of pixel ownership.
enum QuietStep { AlreadyExamined, AwaitScore, Extend, Restart }

fn quiet_step(last: FrameId, id: FrameId, sampled: bool, change: Option<f64>) -> QuietStep {
    if id.sequence.0 <= last.sequence.0 { return QuietStep::AlreadyExamined; }
    if !sampled { return QuietStep::AwaitScore; }
    if last.sequence.0.checked_add(1) == Some(id.sequence.0) && change.is_some_and(|value| value < CHANGE_LIMIT) {
        QuietStep::Extend
    } else {
        QuietStep::Restart
    }
}

/// The selector belongs to the existing slot. The journal keeps the receipt,
/// while the first eligible frame follows the action's actual occurrence.
pub(super) struct Quiet {
    after: SessionTimeUs,
    pub(super) candidate: Option<Candidate>,
}

#[derive(Clone, Copy)]
pub(super) struct Candidate {
    last: FrameId,
    pub(super) since: SessionTimeUs,
    pub(super) frame: FrameId,
}

impl Candidate {
    fn new(frame: FrameId, since: SessionTimeUs) -> Self {
        Self { frame, since, last: frame }
    }

    pub(super) fn eligible_at(self) -> SessionTimeUs {
        SessionTimeUs(self.since.0.saturating_add(QUIET_US))
    }

    pub(super) fn holds(self, id: FrameId) -> bool {
        id == self.frame || (id.epoch == self.last.epoch && id.sequence.0 > self.last.sequence.0)
    }
}

impl State {
    pub(super) fn settling(after: SessionTimeUs) -> Self {
        Self::Settling(Quiet { after, candidate: None })
    }

    pub(super) fn candidate(&self) -> Option<Candidate> {
        match self { Self::Settling(q) => q.candidate, _ => None }
    }
}

impl Stills {
    /// Reuse an already chosen Next even when its pixels have finished encoding.
    pub(super) fn settling_from_next(&self, after: SessionTimeUs, next: &Selected) -> State {
        let Selected::Retained(id) = next else { return State::settling(after) };
        let candidate = self.copies.get(id).map(|work| Candidate::new(*id, work.source_time()));
        State::Settling(Quiet { after, candidate })
    }

    pub(in crate::platform::windows) fn settled_history_start(&self, epoch: crate::protocol::AdmissionEpoch,
        first: SessionTimeUs) -> SessionTimeUs {
        self.public.iter().filter(|s| s.admission == epoch)
            .filter_map(|s| s.state.candidate()).fold(first, |at, c| at.min(c.since))
    }

    pub(super) fn settle_step(&mut self, step: Step<'_>, current: Option<Interval>,
        input_before: Option<SessionTimeUs>,
    ) {
        self.expire_settling(current, step.now);
        let Some(interval) = current else {
            for slot in &mut self.public {
                if let State::Settling(q) = &mut slot.state { q.candidate = None; }
            }
            return;
        };
        if !self.public.iter().any(|s| matches!(s.state, State::Settling(_))) { return; }
        let resume = step.policy.bans.settled_resume(interval.admission, step.now);
        self.track_quiet(step.history, interval, resume, step.now, input_before);
    }

    fn expire_settling(&mut self, current: Option<Interval>, now: SessionTimeUs) {
        for slot in &mut self.public {
            if !matches!(slot.state, State::Settling(_)) { continue; }
            if slot.interval.is_none() {
                slot.state = State::dropped(DropReason::NoApprovedSettledInterval);
            } else if now.0.saturating_sub(slot.at.0) >= SETTLED_US {
                slot.state = State::dropped(DropReason::SettledDeadline);
            } else if current.is_some() && slot.interval != current {
                slot.state = State::dropped(DropReason::CaptureIntervalChanged);
            }
        }
    }

    fn track_quiet(&mut self, history: &FrameHistory, interval: Interval, resume: Option<SessionTimeUs>,
        now: SessionTimeUs, input_before: Option<SessionTimeUs>) {
        let mut oldest: Option<FrameId> = None;
        for slot in &mut self.public {
            let State::Settling(q) = &mut slot.state else { continue };
            // A whole prohibition can pass between polls. Reopening is inclusive.
            if let Some(at) = resume {
                q.after = q.after.max(SessionTimeUs(at.0.saturating_sub(1)));
                if q.candidate.is_some_and(|c| c.since < at) { q.candidate = None; }
            }
            let candidate = match q.candidate {
                Some(c) => c,
                None => match super::super::still_time::next(history, interval, q.after) {
                    Ok(Some(row)) => {
                        let c = Candidate::new(row.metadata.id, row.metadata.source_t_us);
                        q.candidate = Some(c);
                        c
                    }
                    Ok(None) => continue,
                    Err(missing) => {
                        slot.state = State::Selected(Selected::Missing(missing));
                        continue;
                    }
                }
            };
            if oldest.is_none_or(|id| candidate.last.sequence.0 < id.sequence.0) {
                oldest = Some(candidate.last);
            }
        }
        // Scan adjacent scores once per monitor, including any history needed
        // by a late action. Never move a later candidate back to an older frame.
        let Some(mut last) = oldest else { return };
        for frame in &history.records {
            let meta = &frame.metadata;
            if !interval.contains(meta) { continue; }
            let decision = quiet_step(last, meta.id, frame.sampled_revision.is_some(), frame.change);
            if matches!(decision, QuietStep::AlreadyExamined) { continue; }
            // A missing comparison concerns only candidates that cross it.
            // A later Next can start at that frame without the previous score.
            if !matches!(decision, QuietStep::AwaitScore) {
                for slot in &mut self.public {
                    let State::Settling(Quiet { candidate: Some(c), .. }) = &mut slot.state else { continue };
                    if c.last != last { continue; }
                    if matches!(decision, QuietStep::Restart) {
                        *c = Candidate::new(meta.id, meta.source_t_us);
                    } else {
                        c.last = meta.id;
                    }
                }
            }
            last = meta.id;
        }
        for slot in &mut self.public {
            let Some(c) = slot.state.candidate() else { continue };
            let at = c.eligible_at();
            if c.last != last || now < at || input_before.is_none_or(|before| before <= at) { continue; }
            slot.settled_confirmed_t_us = Some(now);
            slot.state = State::Selected(Selected::Retained(c.frame));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::super::{native::NativeFrame, readback::fixture_pixels, still_png};

    #[test]
    fn private_quiet_rank_does_not_promote_observe_and_equal_roles_share_priority() {
        use super::super::slot::{Public, Role, Trigger};
        use still_png::Priority;
        let (png, mut rows, mut worker) = still_png::Worker::new(1);
        let (_, mut owner) = Stills::new(rows.remove(0), Default::default());
        let pixels = fixture_pixels(1);
        let meta = pixels.metadata.clone();
        let scope = Interval { geometry: meta.geometry.id, capture: meta.id.epoch,
            admission: meta.admission, elevated: false };
        let mut history = FrameHistory::default();
        history.records.push_back(NativeFrame::record(meta.clone().into()));
        owner.remember(meta.clone().into());
        owner.receive_copy(meta.id, Ok(pixels));
        let mut slot = Public::new(Trigger::Settled, Role::Image, SessionTimeUs(0), scope.geometry,
            scope.admission, State::settling(SessionTimeUs(0)));
        slot.interval = Some(scope);
        owner.public.push_back(slot);
        owner.track_quiet(&history, scope, None, meta.source_t_us, None);
        for (trigger, role, expected, messages) in [
            (Trigger::Observe, Role::Image, Priority::Idle, 1),
            (Trigger::PreAction, Role::Seen, Priority::BeforeSeen, 1),
            (Trigger::PreMotion, Role::Before, Priority::BeforeSeen, 0),
        ] {
            owner.public.push_back(Public::new(trigger, role, meta.source_t_us, meta.geometry.id,
                meta.admission, State::Selected(Selected::Retained(meta.id))));
            owner.work(&history, &Default::default(), &png, meta.source_t_us);
            assert_eq!(worker.fixture_incoming(), messages);
            worker.receive_jobs();
            assert_eq!(worker.fixture_jobs(), (1, 1));
            assert_eq!(worker.fixture_head(), expected);
        }
    }

    #[test]
    fn quiet_first_survives_rotation_but_not_an_equal_time_reset() {
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut owner) = Stills::new(rows.remove(0), Default::default());
        let mut history = FrameHistory::default();
        for n in 1..=2 {
            history.records.push_back(NativeFrame::record(fixture_pixels(n).metadata.into()));
        }
        let first = history.records[0].metadata.clone();
        let second = history.records[1].metadata.clone();
        let scope = Interval { geometry: first.geometry.id, capture: first.id.epoch,
            admission: first.admission, elevated: false };
        let start = SessionTimeUs(0);
        use super::super::slot::{Public, Role, Trigger};
        let mut slot = Public::new(Trigger::Settled, Role::Image, start, scope.geometry, scope.admission,
            State::settling(start));
        slot.interval = Some(scope);
        owner.public.push_back(slot);
        let scan = |owner: &mut Stills, history: &FrameHistory| owner.track_quiet(history, scope, None, start, None);
        scan(&mut owner, &history);
        let run = owner.public[0].state.candidate().unwrap();
        assert_eq!(run.frame, first.id);
        assert!(run.holds(first.id) && run.holds(second.id));
        history.records[1].sampled_revision = Some(1);
        history.records[1].change = Some(0.0019);
        history.records.pop_front();
        history.last_evicted = Some((*first).clone());
        scan(&mut owner, &history);
        assert_eq!(owner.public[0].state.candidate().unwrap().frame, first.id);
        assert!(!owner.public[0].state.candidate().unwrap().holds(second.id));
        owner.public[0].state = State::settling(start);
        scan(&mut owner, &history);
        assert!(matches!(owner.public[0].state, State::Selected(Selected::Missing(_))));
        owner.public[0].state = State::settling(first.source_t_us);
        scan(&mut owner, &history);
        assert_eq!(owner.public[0].state.candidate().unwrap().frame, second.id);
        let mut third = NativeFrame::record(fixture_pixels(3).metadata.into());
        third.sampled_revision = Some(2);
        third.change = Some(CHANGE_LIMIT);
        let changed = third.metadata.id;
        history.records.push_back(third);
        scan(&mut owner, &history);
        assert_eq!(owner.public[0].state.candidate().unwrap().frame, changed);
        assert!(!owner.public[0].state.candidate().unwrap().holds(second.id));
        assert!(matches!(quiet_step(second.id, changed, true, None), QuietStep::Restart));
        assert!(matches!(quiet_step(first.id, changed, true, Some(0.0)), QuietStep::Restart));
    }
}

#[cfg(test)]
mod interruption_tests {
    use super::*;
    use super::super::{
        AdmissionBoundary, scheduling_tests::command_fixture,
        slot::{Public, Role, SlotOutcome, Trigger},
    };
    use super::super::super::{
        context::{FramePolicy, identity::WindowProcess}, controller::WorkerSession,
        native::NativeFrame, readback::fixture_pixels, still_png,
    };
    use crate::protocol::{QpcTick, WindowId, ipc::ProcessInstance};
    use std::num::NonZeroU32;

    // Replay the selection stage only. Each slot shares the same monitor.
    // Keep old metadata in history, including when a poll saw no source.
    fn replay(
        actions: &[i64], first: i64, gap: Option<(i64, i64, bool)>,
        fresh: Option<i64>, now: i64, input_before: i64,
    ) -> Stills {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (mode, mut history) = command_fixture();
        let (_, mut rows, _png) = still_png::Worker::new(1);
        let (_, mut owner) = Stills::new(rows.remove(0), Default::default());
        let policy = FramePolicy::default();
        let window = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 } };
        let frame = |seq, time| {
            let mut meta = fixture_pixels(seq).metadata.clone();
            meta.source_t_us = SessionTimeUs(time);
            meta.recv_t_us = SessionTimeUs(time);
            let mut row = NativeFrame::record(meta.into());
            row.sampled_revision = Some(seq);
            // Equal-looking frames across a ban must still start a new run.
            row.change = Some(0.0);
            row
        };
        let old = frame(1, first);
        let admission = old.metadata.admission;
        let start = AdmissionBoundary { epoch: admission, qpc: QpcTick(0), time: SessionTimeUs(0) };
        let _ = policy.publish(Some(window), SessionTimeUs(actions[0]), start, false);
        let interval = policy.still_snapshot().still_interval(mode.geometry.id,
            mode.capture_epoch, admission, SessionTimeUs(first), None).expect("initial approval");
        for &at in actions {
            assert!(at < first);
            let mut slot = Public::new(Trigger::Settled, Role::Image, SessionTimeUs(at),
                interval.geometry, admission, State::settling(SessionTimeUs(at)));
            slot.interval = Some(interval);
            owner.public.push_back(slot);
        }
        let poll = |owner: &mut Stills, history: &FrameHistory, time, before, approved| {
            let snapshot = policy.still_snapshot();
            let step = Step { history, mode: &mode, policy: &snapshot, config: worker.config(),
                admission, now: SessionTimeUs(time) };
            let current = snapshot.still_interval(mode.geometry.id, mode.capture_epoch, admission, step.now, None);
            assert_eq!(current.is_some(), approved);
            owner.settle_step(step, current, Some(SessionTimeUs(before)));
        };
        history.records.push_back(old);
        poll(&mut owner, &history, first, first, true);
        assert!(owner.public[0].state.candidate().is_some());
        if let Some((ban, resume, observed)) = gap {
            assert!(first < ban && ban < resume && resume <= now);
            policy.fixture_foreground_change(SessionTimeUs(ban));
            if observed {
                poll(&mut owner, &history, ban, ban, false);
                assert!(owner.public[0].state.candidate().is_none());
            }
            let _ = policy.publish(Some(window), SessionTimeUs(resume), start, false);
        }
        if let Some(at) = fresh {
            assert!(at <= now);
            history.records.push_back(frame(2, at));
        }
        poll(&mut owner, &history, now, input_before, true);
        owner
    }

    fn trace(owner: &Stills, case: &str, now: i64) {
        let candidate = owner.public[0].state.candidate().map(|q| q.since.0);
        let confirmed = owner.public.iter().filter(|s| s.settled_confirmed_t_us.is_some()).count();
        let old = owner.public.iter().filter(|s| matches!(s.state,
            State::Selected(Selected::Retained(id)) if id.sequence.0 == 1)).count();
        eprintln!("PERF_LAST phase=settled_gap case={case} now_us={now} slots={} candidate_us={candidate:?} confirmed={confirmed} old_selected={old}", owner.public.len());
    }

    fn pending(owner: &Stills, count: usize) {
        assert_eq!(owner.public.len(), count);
        assert!(owner.public.iter().all(|s| matches!(s.state, State::Settling(_))
            && s.settled_confirmed_t_us.is_none()), "premature resolution");
    }

    fn selected(owner: &Stills, seq: u64, now: i64) {
        assert_eq!(owner.public.len(), 1);
        assert!(matches!(owner.public[0].state,
            State::Selected(Selected::Retained(id)) if id.sequence.0 == seq));
        assert_eq!(owner.public[0].settled_confirmed_t_us, Some(SessionTimeUs(now)));
    }

    #[test]
    fn r17_settled_gap_977() {
        let now = 40_157_180;
        let owner = replay(&[38_256_146], 38_359_781,
            Some((38_649_994, 40_153_926, true)), None, now, now);
        trace(&owner, "977", now);
        pending(&owner, 1);
        assert!(owner.public[0].state.candidate().is_none());
    }

    #[test]
    fn r17_settled_gap_shared_437_443_471_477_483() {
        let now = 18_560_215;
        let actions = [16_136_119, 16_160_109, 16_648_279, 16_688_115, 16_744_133];
        let owner = replay(&actions, 16_772_568,
            Some((17_177_942, 18_553_611, true)), None, now, now);
        trace(&owner, "shared", now);
        pending(&owner, 5);
        assert!(owner.public[0].state.candidate().is_none());
    }

    #[test]
    fn r17_settled_gap_between_polls() {
        // Only one microsecond of the first 500 ms is missing.
        let owner = replay(&[10], 100, Some((500_099, 500_100, false)), None, 500_100, 500_101);
        trace(&owner, "between_polls", 500_100);
        pending(&owner, 1);
        assert!(owner.public[0].state.candidate().is_none());
    }

    #[test]
    fn r17_settled_gap_restart_at_reopening() {
        let gap = Some((250_000, 700_000, true));
        let run = |t| replay(&[10], 100, gap, Some(700_000), t, t + 1);
        let early = run(1_199_999);
        let exact = run(1_200_000);
        trace(&early, "fresh_499999", 1_199_999);
        trace(&exact, "fresh_500000", 1_200_000);
        pending(&early, 1);
        assert_eq!(early.public[0].state.candidate().unwrap().since, SessionTimeUs(700_000));
        selected(&exact, 2, 1_200_000);
    }

    #[test]
    fn r17_settled_gap_uninterrupted_and_input_prefix() {
        let run = |t, before| replay(&[10], 100, None, None, t, before);
        pending(&run(500_099, 500_100), 1);
        pending(&run(500_101, 500_100), 1);
        selected(&run(500_101, 500_101), 1, 500_101);
        selected(&run(500_100, 500_101), 1, 500_100);
    }

    #[test]
    fn r17_settled_gap_retained_candidate_after_rotation() {
        let owner = replay(&[10], 100, None, None, 499_999, 499_999);
        let epoch = owner.public[0].admission;
        let first = SessionTimeUs(300_000);
        assert_eq!(owner.settled_history_start(epoch, first), SessionTimeUs(100));
        assert_eq!(owner.settled_history_start(epoch, SessionTimeUs(50)), SessionTimeUs(50));
        assert_eq!(owner.settled_history_start(crate::protocol::AdmissionEpoch(epoch.0 + 1), first), first);
    }

    #[test]
    fn r17_settled_gap_original_deadline() {
        let gap = Some((250_000, 9_900_000, true));
        let owner = replay(&[10, 11], 100, gap, None, 10_000_010, 10_000_010);
        trace(&owner, "deadline", 10_000_010);
        assert_eq!(owner.public.len(), 2);
        assert!(matches!(owner.public[0].state,
            State::Done(SlotOutcome::Dropped { reason: DropReason::SettledDeadline })));
        assert!(matches!(owner.public[1].state, State::Settling(_)));
    }
}
