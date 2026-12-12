//! Settled stills: a settling slot takes the first frame of a run that
//! stayed quiet for `QUIET_US` after its trigger.

use std::rc::Rc;

use crate::{
    protocol::{FrameId, SessionTimeUs},
    util::raise,
};

use super::super::{native::{FrameHistory, HeldFrame}, still_png, still_time::Interval};
use super::{
    SETTLED_US, Step, Stills,
    slot::{DropReason, Public, Selected, State},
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
    snapshot: Option<(Interval, Option<FrameId>, u64)>,
    pending: Option<super::super::readback_selection::Reply>,
    complete: bool,
}

/// The first frame of the current quiet run, held for the settling slots.
pub(super) struct Candidate {
    interval: Interval,
    last: FrameId,
    pub(super) since: SessionTimeUs,
    pub(super) frame: Rc<HeldFrame>,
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
        self.snapshot = None;
        self.pending = None;
        self.complete = false;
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
        let complete = if self.selection.is_some() {
            self.buffer_quiet(step.history, interval, after)
        } else {
            self.track_quiet(step.history, interval, after)
        };
        if complete {
            self.confirm_quiet(interval, step.now, input_before);
        }
    }

    fn buffer_quiet(&mut self, history: &FrameHistory, interval: Interval, after: SessionTimeUs) -> bool {
        use super::super::readback_selection::{self, Choice, Query};
        use std::sync::mpsc::TryRecvError;
        let snapshot = (interval, history.records.back().map(|f| f.metadata.id), history.change_revision);
        if self.quiet.snapshot.is_some_and(|(old, _, _)| old != interval) { self.quiet.release(); }
        if let Some(reply) = &self.quiet.pending {
            let result = reply.try_recv();
            if matches!(result, Err(TryRecvError::Empty)) { return false; }
            self.quiet.pending = None;
            match result {
                Ok(Ok(Choice::Quiet { run, awaiting_score })) => {
                    if let Some(id) = awaiting_score {
                        // A score already published before this request would have preceded it in the FIFO.
                        let record = history.records.iter().find(|frame| frame.metadata.id == id);
                        if record.is_none() || record.and_then(|frame| frame.sampled_revision)
                            .zip(self.quiet.snapshot).is_some_and(|(sampled, (_, _, requested))| sampled <= requested) {
                            self.settling_history_lost(interval, super::super::still_time::Missing::HistoryLost);
                            return false;
                        }
                    }
                    self.quiet.complete = awaiting_score.is_none();
                    if let Some((candidate, last)) = run {
                        if self.quiet.candidate.as_ref().is_some_and(|old| old.frame.metadata.id != candidate.id) {
                            self.quiet.candidate = None;
                        }
                        let frame = match self.holds.accept_buffer_candidate(candidate, history, still_png::Priority::Settled) {
                            Ok(frame) => frame,
                            Err(super::super::native::RetentionError::HistoryLost) => {
                                self.settling_history_lost(interval, super::super::still_time::Missing::HistoryLost);
                                return false;
                            }
                            Err(super::super::native::RetentionError::Capacity) => {
                                self.drop_settling(DropReason::SettledRetentionPressure, |slot| slot.interval == Some(interval));
                                self.quiet.reset();
                                return false;
                            }
                        };
                        self.quiet.candidate = Some(Candidate { interval, last, since: frame.metadata.source_t_us, frame });
                    }
                }
                Ok(Err(missing)) => {
                    self.settling_history_lost(interval, missing);
                    return false;
                }
                _ => {
                    self.drop_settling(DropReason::StillJobCapacity, |slot| slot.interval == Some(interval));
                    self.quiet.reset();
                    return false;
                }
            }
        }
        if self.quiet.snapshot == Some(snapshot) { return self.quiet.complete; }
        let (input, notify) = self.selection.as_ref().expect("CPU selection owner");
        let run = self.quiet.candidate.as_ref().map(|quiet| (quiet.frame.metadata.id, quiet.last));
        self.quiet.pending = Some(readback_selection::single(input, notify.clone(), history, interval, Query::Quiet(after, run)));
        self.quiet.snapshot = Some(snapshot);
        false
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
            // Release the previous candidate before claiming another distinct hold.
            self.quiet.release();
            let Selected::Retained(candidate) = self.retain(Ok(frame), still_png::Priority::Settled) else {
                self.drop_settling(DropReason::SettledRetentionPressure, |slot| slot.interval == Some(interval));
                return true;
            };
            self.quiet.candidate = Some(Candidate { interval, last: meta.id, since: meta.source_t_us, frame: candidate });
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
                slot.state = State::Selected(Selected::Retained(Rc::clone(&quiet.frame)));
            }
        }
        self.quiet.reset();
    }

    /// End the settling slots that `scope` selects with `reason`.
    pub(super) fn drop_settling(&mut self, reason: DropReason, scope: impl Fn(&Public) -> bool) {
        for slot in &mut self.public {
            if matches!(slot.state, State::Settling) && scope(slot) {
                slot.state = State::dropped(reason);
            }
        }
    }
}
