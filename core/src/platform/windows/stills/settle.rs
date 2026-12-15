//! Settled stills: a settling slot takes the first frame of a run that
//! stayed quiet for `QUIET_US` after its trigger.


use crate::{
    protocol::{FrameId, SessionTimeUs},
    util::raise,
};

use super::super::{native::FrameHistory, still_time::Interval};
use super::{
    SETTLED_US, Step, Stills,
    slot::{DropReason, Selected, State},
};

pub(super) const QUIET_US: i64 = 500_000;
const CHANGE_LIMIT: f64 = 0.002;

/// Decision for one in-scope frame, independent of pixel ownership.
pub(in crate::platform::windows) enum QuietStep { AlreadyExamined, AwaitScore, Extend, Restart }

pub(in crate::platform::windows) fn quiet_step(last: Option<FrameId>, id: FrameId, sampled: bool, change: Option<f64>) -> QuietStep {
    let Some(last) = last else { return QuietStep::Restart };
    if id.sequence.0 <= last.sequence.0 { return QuietStep::AlreadyExamined; }
    if !sampled { return QuietStep::AwaitScore; }
    if last.sequence.0.checked_add(1) == Some(id.sequence.0) && change.is_some_and(|value| value < CHANGE_LIMIT) {
        QuietStep::Extend
    } else {
        QuietStep::Restart
    }
}

/// The quiet tracker of the settling slots.
#[derive(Default)]
pub(super) struct Quiet {
    /// Only frames after the latest invalidating action or scroll end can be
    /// quiet; none before one, or after a reset.
    after: Option<SessionTimeUs>,
    candidate: Option<Candidate>,
}

/// The first frame of the current quiet run, held for the settling slots.
pub(super) struct Candidate {
    interval: Interval,
    last: FrameId,
    pub(super) since: SessionTimeUs,
    pub(super) frame: FrameId,
}

impl Candidate {
    // A missing score stops the scan at last. Any later frame can start a new run.
    pub(super) fn holds(&self, id: FrameId) -> bool {
        id == self.frame || (id.epoch == self.last.epoch && id.sequence.0 > self.last.sequence.0)
    }
}

impl Quiet {
    /// An action or a scroll end at `at` restarts the quiet run after it.
    pub(super) fn invalidate(&mut self, at: SessionTimeUs) {
        raise(&mut self.after, at);
        self.release();
    }

    /// Forget the quiet run and its start.
    pub(super) fn reset(&mut self) {
        self.release();
        self.after = None;
    }

    /// Release the candidate's hold; the quiet run starts again.
    pub(super) fn release(&mut self) {
        self.candidate = None;
    }

    pub(super) fn candidate(&self) -> Option<&Candidate> {
        self.candidate.as_ref()
    }
}

impl Stills {
    pub(super) fn settle_step(&mut self, step: Step<'_>, current: Option<Interval>,
        input_before: Option<SessionTimeUs>,
    ) {
        self.expire_settling(current, step.now);
        let Some(interval) = current else {
            self.quiet.release();
            return;
        };
        if !self.public.iter().any(|slot| matches!(slot.state, State::Settling) && slot.interval == current) {
            self.quiet.reset();
            return;
        }
        let Some(after) = self.quiet.after else { return };
        if self.track_quiet(step.history, interval, after) {
            self.confirm_quiet(interval, step.now, input_before);
        }
    }

    fn settling_history_lost(&mut self, interval: Interval, missing: super::super::still_time::Missing) {
        for slot in &mut self.public {
            if matches!(slot.state, State::Settling) && slot.interval == Some(interval) {
                slot.state = State::Selected(Selected::Missing(missing));
            }
        }
        self.quiet.reset();
    }

    /// End the settling slots that cannot be confirmed in `current`.
    fn expire_settling(&mut self, current: Option<Interval>, now: SessionTimeUs) {
        for slot in &mut self.public {
            if !matches!(slot.state, State::Settling) { continue; }
            if slot.interval.is_none() {
                slot.state = State::dropped(DropReason::NoApprovedSettledInterval);
            } else if now.0.saturating_sub(slot.at.0) >= SETTLED_US {
                slot.state = State::dropped(DropReason::SettledDeadline);
            } else if current.is_some() && slot.interval != current {
                slot.state = State::dropped(DropReason::CaptureIntervalChanged);
            }
        }
    }

    /// Follow the quiet candidate of `interval` through the frames after
    /// `after`: a run of consecutive frames each changing less than
    /// `CHANGE_LIMIT`. False while a frame still awaits its change score.
    fn track_quiet(&mut self, history: &FrameHistory, interval: Interval, after: SessionTimeUs) -> bool {
        if self.quiet.candidate.as_ref().is_some_and(|run| run.interval != interval) {
            self.quiet.release();
        }
        if self.quiet.candidate.is_none() && history.last_evicted.as_ref()
            .is_some_and(|meta| interval.contains(meta) && meta.source_t_us > after) {
            self.settling_history_lost(interval, super::super::still_time::Missing::HistoryLost);
            return false;
        }
        for frame in history.records.iter().filter(|frame| interval.contains(&frame.metadata) && frame.metadata.source_t_us > after) {
            let meta = &frame.metadata;
            let previous = self.quiet.candidate.as_mut().filter(|quiet| quiet.interval == interval);
            match quiet_step(previous.as_ref().map(|quiet| quiet.last), meta.id, frame.sampled_revision.is_some(), frame.change) {
                QuietStep::AlreadyExamined => continue,
                QuietStep::AwaitScore => return false,
                QuietStep::Extend => {
                    if let Some(quiet) = previous { quiet.last = meta.id; }
                    continue;
                }
                QuietStep::Restart => {}
            }
            self.quiet.candidate = Some(Candidate { interval, last: meta.id, since: meta.source_t_us, frame: meta.id });
        }
        true
    }

    /// Select the quiet candidate for the settling slots of `interval` once
    /// it stayed quiet for `QUIET_US`.
    fn confirm_quiet(&mut self, interval: Interval, now: SessionTimeUs, input_before: Option<SessionTimeUs>) {
        let Some(quiet) = &self.quiet.candidate else { return };
        let current = Some(interval);
        let eligible_at = SessionTimeUs(quiet.since.0.saturating_add(QUIET_US));
        // Wait for the existing input certification prefix and any
        // in-owner handoff which can still invalidate this candidate.
        if now < eligible_at || input_before.is_none_or(|before| before <= eligible_at) {
            return;
        }
        for slot in &mut self.public {
            if slot.interval == current && matches!(slot.state, State::Settling) {
                slot.settled_confirmed_t_us = Some(now);
                slot.state = State::Selected(Selected::Retained(quiet.frame));
            }
        }
        self.quiet.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::super::{native::NativeFrame, readback::fixture_pixels, still_png};

    #[test]
    fn private_quiet_rank_does_not_promote_public_observe_or_exempt_seen() {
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
        assert!(owner.track_quiet(&history, scope, SessionTimeUs(0)));
        for (trigger, role, expected) in [
            (Trigger::Observe, Role::Image, (Priority::Idle, false)),
            (Trigger::PreAction, Role::Seen, (Priority::BeforeSeen, false)),
            (Trigger::PreMotion, Role::Before, (Priority::BeforeSeen, true)),
        ] {
            owner.public.push_back(Public::new(trigger, role, meta.source_t_us, meta.geometry.id,
                meta.admission, State::Selected(Selected::Retained(meta.id))));
            owner.work(&history, &Default::default(), &png, meta.source_t_us);
            assert_eq!(worker.fixture_incoming(), 1);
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
        owner.quiet.invalidate(start);
        assert!(!owner.track_quiet(&history, scope, start));
        assert_eq!(owner.quiet.candidate().unwrap().frame, first.id);
        let run = owner.quiet.candidate().unwrap();
        assert!(run.holds(first.id) && run.holds(second.id));
        history.records[1].sampled_revision = Some(1);
        history.records[1].change = Some(0.0019);
        history.records.pop_front();
        history.last_evicted = Some((*first).clone());
        assert!(owner.track_quiet(&history, scope, start));
        assert_eq!(owner.quiet.candidate().unwrap().frame, first.id);
        assert!(!owner.quiet.candidate().unwrap().holds(second.id));
        owner.quiet.invalidate(start);
        assert!(!owner.track_quiet(&history, scope, start));
        assert!(owner.quiet.candidate().is_none());
        owner.quiet.invalidate(first.source_t_us);
        assert!(owner.track_quiet(&history, scope, first.source_t_us));
        assert_eq!(owner.quiet.candidate().unwrap().frame, second.id);
        let mut third = NativeFrame::record(fixture_pixels(3).metadata.into());
        third.sampled_revision = Some(2);
        third.change = Some(CHANGE_LIMIT);
        let changed = third.metadata.id;
        history.records.push_back(third);
        assert!(owner.track_quiet(&history, scope, first.source_t_us));
        assert_eq!(owner.quiet.candidate().unwrap().frame, changed);
        assert!(!owner.quiet.candidate().unwrap().holds(second.id));
        assert!(matches!(quiet_step(Some(second.id), changed, true, None), QuietStep::Restart));
        assert!(matches!(quiet_step(Some(first.id), changed, true, Some(0.0)), QuietStep::Restart));
    }
}
