//! CPU frame work shared by still slots and the hand-off of resolved rows.

#[cfg(test)]
use std::time::{Duration, Instant};

use crate::protocol::{CaptureEpoch, FrameId, SessionTimeUs};

use super::super::{readback, still_png, still_time::Missing};
#[cfg(test)]
use super::super::native::NativeImages;
use super::{
    NEXT_US, Stills,
    slot::{DropReason, Role, Selected, SlotOutcome, State, Trigger},
};

#[cfg(feature = "dev-log")]
use super::diagnostics::Event as LogEvent;


// Keep only the decision until a public slot actually uses the rejected copy.
#[cfg(feature = "dev-log")]
struct CapacityTrace {
    occupied: usize,
    scrolls: usize,
    incoming: (bool, still_png::Priority),
    victim: (bool, still_png::Priority),
    busy: bool,
}

/// One job per source frame. Slots can share the outcome in history after
/// the PNG owner has released the pixels.
pub(in crate::platform::windows) struct FrameWork {
    metadata: std::sync::Arc<crate::capture::frame::FrameMetadata>,
    /// Policy of the current public uses. Private candidates affect RAM only.
    publication: Option<still_png::Policy>,
    selected: bool,
    consumer_at: SessionTimeUs,
    /// Retention rank of the live consumers.
    priority: still_png::Priority,
    #[cfg(feature = "dev-log")]
    rejection: Option<CapacityTrace>,
    stage: WorkStage,
}

enum WorkStage {
    Ready(readback::Pixels),
    Readback,
    /// Highest policy already offered for this ticket. It never follows RAM demotion.
    Encoding(still_png::Ticket, still_png::Policy),
    /// The slot outcome; `withdrawn` clears each slot's frame evidence.
    Done { outcome: SlotOutcome, withdrawn: bool },
}

impl FrameWork {
    pub(super) fn source_time(&self) -> SessionTimeUs { self.metadata.source_t_us }

    fn pending(metadata: std::sync::Arc<crate::capture::frame::FrameMetadata>) -> Self {
        Self { publication: None, selected: false, consumer_at: metadata.source_t_us, metadata,
            #[cfg(feature = "dev-log")]
            rejection: None,
            priority: still_png::Priority::Idle, stage: WorkStage::Readback }
    }

    /// Poll the final PNG outcome.
    fn advance(&mut self) {
        let done = |outcome: SlotOutcome, withdrawn: bool| WorkStage::Done { outcome, withdrawn };
        let png_dropped = |reason: still_png::Dropped| SlotOutcome::dropped(DropReason::Png(reason));
        self.stage = match &mut self.stage {
            WorkStage::Readback | WorkStage::Ready(_) => return,
            WorkStage::Encoding(ticket, _) => match ticket.poll() {
                None => return,
                Some(still_png::Outcome::Saved { reference, reused }) => done(SlotOutcome::Saved {
                    image: reference.journal_file(), deduplicated: reused,
                }, false),
                Some(still_png::Outcome::Dropped(reason)) => done(png_dropped(reason),
                    matches!(reason, still_png::Dropped::ApprovalSuppressed)),
                Some(still_png::Outcome::Failed { operation, native_code }) => {
                    done(SlotOutcome::Failed { operation, native_code }, false)
                }
            },
            WorkStage::Done { .. } => return,
        };
    }

    fn publish(&mut self, png: &still_png::Inbox) {
        let Some(policy) = self.publication else { return };
        match &mut self.stage {
            WorkStage::Readback | WorkStage::Done { .. } => return,
            WorkStage::Encoding(ticket, sent) => {
                let mut effective = *sent;
                effective.include(policy);
                if effective != *sent {
                    ticket.promote(effective.priority, effective.exempt);
                    *sent = effective;
                }
                return;
            }
            WorkStage::Ready(_) => {}
        }
        let WorkStage::Ready(pixels) = std::mem::replace(&mut self.stage, WorkStage::Readback)
            else { unreachable!() };
        let (ready, result) = still_png::Ready::new(pixels);
        self.stage = WorkStage::Encoding(ready.ticket(png, result), policy);
        let _ = png.submit(ready, policy.priority, policy.exempt);
    }

    // The monitor replaces its stock on a capture epoch change. Old PNG
    // jobs keep their own allocations until completion.
    fn owns_ram_in(&self, epoch: CaptureEpoch) -> bool {
        self.metadata.id.epoch == epoch && matches!(self.stage, WorkStage::Ready(_) | WorkStage::Encoding(..))
    }

    fn drop_payload(&mut self, reason: DropReason) {
        self.stage = WorkStage::Done { outcome: SlotOutcome::dropped(reason), withdrawn: false };
    }

    fn outcome(&self) -> Option<(SlotOutcome, bool)> {
        match &self.stage {
            WorkStage::Done { outcome, withdrawn } => Some((outcome.clone(), *withdrawn)),
            _ => None,
        }
    }
}

impl Stills {
    pub fn remember(&mut self, metadata: std::sync::Arc<crate::capture::frame::FrameMetadata>) {
        #[cfg(feature = "dev-log")]
        { self.diagnostics.newest_released_by_ban = false; }
        self.copies.insert(metadata.id, FrameWork::pending(metadata));
    }

    pub fn receive_copy(&mut self, id: FrameId, result: Result<readback::Pixels, readback::Rejected>) {
        if result.is_ok() && !self.reclaim_ram(id) {
            if let Some(work) = self.copies.get_mut(&id) {
                #[cfg(any(test, feature = "dev-log"))]
                if work.selected { self.counters.selected_rejected = self.counters.selected_rejected.saturating_add(1); }
                else { self.counters.unconfirmed_rejected = self.counters.unconfirmed_rejected.saturating_add(1); }
                work.drop_payload(DropReason::RetentionCapacity);
            }
            return;
        }
        if let Some(work) = self.copies.get_mut(&id) {
            #[cfg(any(test, feature = "dev-log"))]
            if result.is_ok() && !work.selected { self.counters.spilled = self.counters.spilled.saturating_add(1); }
            work.stage = match result {
                Ok(pixels) => WorkStage::Ready(pixels),
                Err(reason) => WorkStage::Done { outcome: SlotOutcome::dropped(reason.into()),
                    withdrawn: reason == readback::Rejected::ApprovalSuppressed },
            };
        }
        #[cfg(any(test, feature = "dev-log"))]
        self.sample_occupancy(id.epoch);
    }

    #[cfg(test)]
    pub fn has_selected_work(&self) -> bool {
        self.public.iter().any(|slot| matches!(&slot.state,
            State::Selected(Selected::Retained(_)) | State::Work(_)))
    }

    pub fn expire_native_epoch(&mut self) {
        for row in &mut self.public {
            let reading = matches!(&row.state, State::Work(work) if self.copies.get(work).is_some_and(|job| matches!(job.stage, WorkStage::Readback)));
            if reading || matches!(row.state, State::Selected(Selected::Retained(_))) {
                row.state = State::dropped(DropReason::NativeCaptureEpochClosed);
            }
        }
    }

    /// Resolve every open slot at the drain deadline. A PNG job that already
    /// finished keeps its result. A late reply cannot reopen a resolved slot.
    pub fn expire_drain(&mut self, stopping: bool) {
        let reason = DropReason::at_boundary(stopping, DropReason::StopDrainDeadline, DropReason::PauseDrainDeadline);
        for slot in &mut self.public {
            let finished = match &slot.state {
                State::Done(_) => continue,
                State::Work(id) => self.copies.get_mut(id).and_then(|work| { work.advance(); work.outcome() }),
                _ => None,
            };
            if finished.as_ref().is_some_and(|(_, withdrawn)| *withdrawn) {
                slot.withdraw_frame();
            }
            slot.state = State::Done(finished.map_or_else(|| SlotOutcome::dropped(reason), |(outcome, _)| outcome));
        }
    }

    pub fn work(&mut self, history: &super::FrameHistory, bans: &super::super::context::BanSnapshot,
        png: &still_png::Inbox, now: SessionTimeUs) -> SessionTimeUs {
        self.select_waiting(history, now);
        self.attach_shared_work(bans);
        self.refresh_confirmation();
        #[cfg(any(test, feature = "dev-log"))]
        if let Some(frame) = history.records.back() { self.sample_occupancy(frame.metadata.id.epoch); }
        for work in self.copies.values_mut() { work.advance(); }
        self.submit_png(png);
        self.advance_slots();
        self.finish_rows()
    }

    pub fn transfer_pending(&self, id: FrameId) -> bool {
        self.copies.get(&id).is_some_and(|work| work.publication.is_some() && matches!(work.stage, WorkStage::Readback))
    }

    pub fn pending_stages(&self) -> (bool, bool) {
        (self.copies.values().any(|work| work.publication.is_some() && matches!(work.stage, WorkStage::Readback)),
            self.copies.values().any(|work| matches!(work.stage, WorkStage::Encoding(..))))
    }

    pub fn retire(&mut self, id: FrameId) {
        if self.public.iter().any(|slot| slot.state.candidate().is_some_and(|c| c.frame == id)) { return; }
        if self.copies.get(&id).is_some_and(|work| !work.selected && !matches!(work.stage, WorkStage::Encoding(..))) {
            self.copies.remove(&id);
        }
    }

    pub fn clear_history(&mut self) {
        self.copies.retain(|_, work| work.selected || matches!(work.stage, WorkStage::Encoding(..)));
    }

    pub fn close_input(&mut self) {
        for work in self.copies.values_mut() {
            if matches!(work.stage, WorkStage::Readback) { work.drop_payload(DropReason::CaptureFailed); }
        }
    }

    /// Select the next frame of each waiting public slot, up to `NEXT_US`
    /// after its trigger.
    pub(super) fn select_waiting(&mut self, history: &super::FrameHistory, now: SessionTimeUs) {
        for index in 0..self.public.len() {
            let slot = &self.public[index];
            let (Some(interval), State::Selected(selection @ (Selected::Waiting | Selected::AwaitNext(_)))) =
                (slot.interval, &slot.state) else { continue };
            let at = slot.at;
            // The deadline ends waiting for new captures. Service a history
            // advance already delivered, even when this poll was delayed.
            let expired = now.0.saturating_sub(at.0) >= NEXT_US;
            let selected = if selection.needs_next(history) {
                let end = slot.adjustment.map_or(at, |adjustment| adjustment.boundary);
                match self.select_next(history, interval, end) {
                    Selected::Waiting | Selected::AwaitNext(_) if expired => Selected::Missing(Missing::NoEligibleFrame),
                    selected => selected,
                }
            } else if expired {
                Selected::Missing(Missing::NoEligibleFrame)
            } else { continue };
            self.public[index].state = State::Selected(selected);
        }
    }

    /// Submit from the public event slots. A held frame can predate the event
    /// that selected it, and its pixels can become ready before an older source.
    fn submit_png(&mut self, png: &still_png::Inbox) {
        for slot in &self.public {
            if let State::Work(id) = &slot.state && let Some(work) = self.copies.get_mut(id) {
                work.publish(png);
            }
        }
    }

    /// Resolve slots without a usable frame and collect finished work.
    fn advance_slots(&mut self) {
        for slot in &mut self.public {
            match &mut slot.state {
                State::Selected(Selected::Missing(Missing::NoEligibleFrame)) if matches!(slot.trigger, Trigger::Final) => {
                    slot.state = State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch);
                }
                State::Selected(Selected::Missing(reason)) => {
                    slot.state = State::Done(SlotOutcome::Unavailable { reason: *reason });
                }
                State::Work(work) => {
                    if let Some((outcome, withdrawn)) = self.copies.get(work).and_then(FrameWork::outcome) {
                        if withdrawn { slot.withdraw_frame(); }
                        slot.state = State::Done(outcome);
                    }
                }
                _ => {}
            }
        }
    }

    fn attach_shared_work(&mut self, bans: &super::super::context::BanSnapshot) {
        for slot in &mut self.public {
            let (State::Selected(Selected::Retained(id)) | State::Work(id)) = &slot.state else { continue };
            let id = *id;
            let Some(work) = self.copies.get_mut(&id) else {
                slot.state = State::Done(SlotOutcome::Unavailable { reason: Missing::HistoryLost });
                continue;
            };
            let meta = &work.metadata;
            if bans.rejects(meta) {
                slot.withdraw_frame();
                slot.state = State::dropped(DropReason::FrameNotApproved);
            } else if let Some((prefix, reason)) = slot.closed_selection
                && (meta.admission != prefix.epoch || meta.source_t_us >= prefix.time || meta.recv_t_us >= prefix.time) {
                slot.state = State::dropped(reason);
            } else {
                #[cfg(feature = "dev-log")]
                if let Some(trace) = work.rejection.take() {
                    crate::devlog::devlog!("still_capacity", "trigger_us={} frame={},{},{} occupied={} scrolls={} incoming={:?} victim={:?} busy={}",
                        slot.at.0, id.monitor.0, id.epoch.0, id.sequence.0, trace.occupied,
                        trace.scrolls, trace.incoming, trace.victim, trace.busy);
                }
                if matches!(slot.state, State::Selected(_)) {
                    slot.record_frame(meta);
                    slot.state = State::Work(id);
                }
            }
        }
    }

    /// Recompute permission from live authorized consumers. History/private
    /// references are never permission to publish, including after revocation.
    pub(super) fn refresh_confirmation(&mut self) {
        for (id, work) in &mut self.copies {
            let mut selected = false;
            let mut publication: Option<still_png::Policy> = None;
            let mut priority = still_png::Priority::Idle;
            let mut consumer_at: Option<SessionTimeUs> = None;
            let mut rank = |p: still_png::Priority, at: SessionTimeUs| {
                priority = priority.max(p);
                consumer_at = Some(consumer_at.map_or(at, |old| old.max(at)));
            };
            for slot in &self.public {
                if let Some(candidate) = slot.state.candidate() && candidate.frame == *id {
                    rank(still_png::Priority::Settled, candidate.since);
                }
                let same = match &slot.state {
                    State::Work(frame) | State::Selected(Selected::Retained(frame)) => frame == id,
                    _ => false,
                };
                if same {
                    selected = true;
                    let role = still_png::Policy { priority: slot.priority(),
                        exempt: slot.trigger.paired() && matches!(slot.role, Role::Before) };
                    if let Some(policy) = &mut publication { policy.include(role); }
                    else { publication = Some(role); }
                    rank(role.priority, slot.at);
                }
            }
            for scroll in &self.scrolls {
                if let Selected::Retained(next) = &scroll.next && next == id {
                    selected = true;
                    rank(still_png::Priority::Next, scroll.end);
                }
            }
            if selected && !work.selected {
                #[cfg(any(test, feature = "dev-log"))]
                { self.counters.promoted = self.counters.promoted.saturating_add(1); }
                #[cfg(feature = "dev-log")]
                self.diagnostics.note(LogEvent::Promote, None);
            }
            work.selected = selected;
            work.publication = publication;
            work.priority = priority;
            work.consumer_at = consumer_at.unwrap_or(work.metadata.source_t_us);
        }
    }

    #[cfg(any(test, feature = "dev-log"))]
    fn sample_occupancy(&mut self, epoch: CaptureEpoch) {
        let mut selected = 0;
        let mut unconfirmed = 0;
        for work in self.copies.values().filter(|work| work.owns_ram_in(epoch)) {
            if work.selected { selected += 1; } else { unconfirmed += 1; }
        }
        self.counters.ram_peak = self.counters.ram_peak.max(selected + unconfirmed);
        self.counters.selected_peak = self.counters.selected_peak.max(selected);
        self.counters.unconfirmed_peak = self.counters.unconfirmed_peak.max(unconfirmed);
    }

    fn reclaim_ram(&mut self, incoming: FrameId) -> bool {
        let rank = self.copies.get(&incoming).map(|work| (work.selected, work.priority));
        // Drain completed PNG tickets before counting their storage. A ticket
        // from an earlier stock still needs its result, but cannot be a victim.
        let mut occupied = 0;
        let victim = self.copies.values_mut().filter_map(|work| {
            work.advance();
            if !work.owns_ram_in(incoming.epoch) { return None; }
            occupied += 1;
            Some(work)
        }).min_by_key(|work| (work.selected, work.priority, std::cmp::Reverse(work.consumer_at)));
        if occupied < readback::BURST_IMAGES { return true; }
        let (Some(victim), Some(rank)) = (victim, rank) else { return false };
        // Compare categories before roles. Never bypass a busy victim.
        if rank <= (victim.selected, victim.priority) || !matches!(victim.stage, WorkStage::Ready(_)) {
            #[cfg(feature = "dev-log")]
            {
                let trace = CapacityTrace {
                    occupied, scrolls: self.scrolls.len(), incoming: rank,
                    victim: (victim.selected, victim.priority),
                    busy: !matches!(victim.stage, WorkStage::Ready(_)),
                };
                if let Some(work) = self.copies.get_mut(&incoming) { work.rejection = Some(trace); }
            }
            return false;
        }
        #[cfg(any(test, feature = "dev-log"))]
        if victim.selected { self.counters.selected_evicted = self.counters.selected_evicted.saturating_add(1); }
        else { self.counters.unconfirmed_evicted = self.counters.unconfirmed_evicted.saturating_add(1); }
        #[cfg(feature = "dev-log")]
        self.diagnostics.note(if victim.selected { LogEvent::EvictSelected } else { LogEvent::EvictUnconfirmed }, Some(readback::BURST_IMAGES));
        victim.drop_payload(DropReason::RetentionLowerPriority);
        true
    }

    pub fn retained_sources(&self, sources: &mut Vec<(crate::protocol::AdmissionEpoch,
        crate::package::revocation::timeline::Bounds)>) {
        sources.extend(self.copies.values().map(|work| work.metadata.retained_source()));
    }

    /// Keep a predecessor for late input in the same interval. Never discard a
    /// live use, a pending capture, or the result of a published job here.
    pub(super) fn release_history(&mut self, step: super::Step<'_>, input_before: Option<SessionTimeUs>) {
        let history = step.history;
        let before = input_before.filter(|_| self.start.is_none()
            && self.deferred_save.is_none() && self.saves.is_empty()
            && !self.public.iter().any(|slot| slot.unselected() && slot.state.candidate().is_none()))
            .and_then(|at| {
                let (n, d) = step.mode.refresh_numerator.zip(step.mode.refresh_denominator)?;
                if n == 0 { return None; }
                let delay = step.config.calibrations().iter().map(|c| c.receipt_delay_p999_us.0).max().unwrap_or(0);
                let lookback = delay.saturating_add((1_000_000 * u64::from(d.get())).div_ceil(u64::from(n)));
                at.0.checked_sub(i64::try_from(lookback).ok()?).map(SessionTimeUs)
            });
        // Next and quiet replay both start strictly after the burst end.
        // Keep that suffix even while input certification lags behind. The
        // ordinary lookback and the selected-frame guards still apply.
        let before = before.map(|limit| self.scrolls.iter().fold(limit, |at, burst| at.min(burst.end)));
        // A newer record inside a known foreground ban cannot supersede
        // the predecessor needed by a delayed click. Keep only its actual ID.
        let predecessor = before.and_then(|threshold| {
            let window = step.policy.bans.preaction_window(step.admission, input_before?)?;
            if window.latest >= threshold { return None; }
            let interval = super::Interval { geometry: step.mode.geometry.id, capture: step.mode.capture_epoch,
                admission: step.admission, elevated: false };
            history.last_matching(|f| interval.contains(f) && super::super::still_time::inside_window(f, window))
                .map(|r| r.metadata.id)
        });
        self.copies.retain(|id, work| {
            if work.selected || self.public.iter().any(|slot| slot.state.candidate().is_some_and(|c| c.holds(*id)))
                || matches!(work.stage, WorkStage::Encoding(..)) { return true; }
            if history.records.front().is_none_or(|first| first.metadata.id.epoch != id.epoch || first.metadata.id.sequence.0 > id.sequence.0) { return false; }
            if !matches!(work.stage, WorkStage::Ready(_)) { return true; }
            // An open ban may later end at or before this frame's source.
            let (epoch, bounds) = work.metadata.retained_source();
            if step.policy.bans.closed_prohibition(epoch, bounds) {
                #[cfg(feature = "dev-log")]
                if history.records.back().is_some_and(|last| last.metadata.id == *id) {
                    self.diagnostics.newest_released_by_ban = true;
                }
                return false;
            }
            if predecessor == Some(*id) { return true; }
            let Some(before) = before else { return true };
            let meta = &work.metadata;
            let interval = super::Interval { geometry: meta.geometry.id, capture: id.epoch, admission: meta.admission,
                elevated: meta.capture_source == crate::package::metadata::SelectedSourceKind::Elevated };
            !history.records.iter().rev().take_while(|r| r.metadata.id != *id)
                .any(|r| r.metadata.source_t_us < before && interval.contains(&r.metadata))
        });
    }

    /// Emit resolved halves before advancing past their original registrations.
    fn finish_rows(&mut self) -> SessionTimeUs {
        let log = &mut self.drop_log;
        let mut before = self.receipt;
        if let Some(ticket) = self.start.as_ref().and_then(|start| start.reservation.as_ref()) {
            before = before.min(ticket.at);
        }
        let mut ready = Vec::new();
        self.public.retain_mut(|slot| {
            let State::Done(outcome) = &slot.state else {
                if let Some(ticket) = &slot.reservation { before = before.min(ticket.at); }
                return true;
            };
            if let Some(ticket) = slot.reservation.take() {
                ready.push(ticket.complete(slot.row(outcome, log)));
            }
            false
        });
        self.rows.finish_batch(ready);
        before
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use super::super::super::readback::fixture_pixels;
    use super::super::slot::{Public, Trigger};

    fn add(stills: &mut Stills, pixels: readback::Pixels, selected: bool, priority: still_png::Priority) -> FrameId {
        let id = pixels.metadata.id;
        stills.remember(pixels.metadata.clone().into());
        let work = stills.copies.get_mut(&id).unwrap();
        work.selected = selected;
        work.publication = selected.then_some(still_png::Policy { priority, exempt: false });
        work.priority = priority;
        stills.receive_copy(id, Ok(pixels));
        id
    }

    #[test]
    fn r17_preaction_compare_retention_and_late_ban() {
        use super::super::{Step, scheduling_tests::command_fixture};
        use super::super::super::{context::FramePolicy, controller::WorkerSession, native::NativeFrame};
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let at = SessionTimeUs(100_000);
        for (advance, late) in [(false, false), (true, false), (true, true)] {
            let (mut mode, mut history) = command_fixture();
            mode.refresh_numerator = Some(100);
            mode.refresh_denominator = Some(std::num::NonZeroU32::MIN);
            let (_, mut rows, _png) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let owner = FramePolicy::default();
            let mut older = fixture_pixels(1);
            older.metadata.source_t_us = SessionTimeUs(80_000);
            older.metadata.recv_t_us = SessionTimeUs(80_001);
            let admission = older.metadata.admission;
            history.records.push_back(NativeFrame::record(older.metadata.clone().into()));
            let id = add(&mut stills, older, false, still_png::Priority::Idle);
            let mut newer = fixture_pixels(2);
            newer.metadata.source_t_us = SessionTimeUs(87_000);
            newer.metadata.recv_t_us = SessionTimeUs(87_001);
            history.records.push_back(NativeFrame::record(newer.metadata.clone().into()));
            add(&mut stills, newer, false, still_png::Priority::Idle);
            if !late { owner.fixture_foreground_change(SessionTimeUs(84_000)); }
            stills.release_history(Step { history: &history, mode: &mode, policy: &owner.still_snapshot(),
                config: worker.config(), admission, now: at }, advance.then_some(at));
            if late { owner.fixture_foreground_change(SessionTimeUs(84_000)); }
            let policy = owner.still_snapshot();
            assert!(!policy.bans.rejects(&history.records[0].metadata));
            assert!(policy.bans.rejects(&history.records[1].metadata));
            assert_eq!(history.records.len(), 2);
            let ready = stills.copies.contains_key(&id);
            use crate::protocol::{Evidence, WindowId, ipc::{ForegroundAtReceipt, ProcessInstance}};
            use super::super::{Command, scheduling_tests::opening};
            let Command::Opening(mut click) = opening(crate::capture::observation::ProvisionalInputKind::PreAction,
                1, at.0) else { unreachable!() };
            click.raw_click = true;
            click.request.geometry = Evidence::Observed(mode.geometry.id);
            click.request.foreground_at_receipt = Some(ForegroundAtReceipt { window: WindowId(1),
                process: ProcessInstance { pid: std::num::NonZeroU32::MIN, creation_filetime: 5 }, focus: None });
            stills.select_action(click, Step { history: &history, mode: &mode, policy: &policy,
                config: worker.config(), admission, now: at });
            assert_eq!(stills.public.len(), 2);
            assert!(stills.public.iter().all(|slot| matches!(slot.state, State::Selected(Selected::Retained(key)) if key == id)));
            stills.attach_shared_work(&policy.bans);
            eprintln!("PERF_LAST phase=preaction_pixels advance={advance} late={late} present={ready}");
            if late {
                assert!(!ready);
                assert!(stills.public.iter().all(|slot| matches!(slot.state,
                    State::Done(SlotOutcome::Unavailable { reason: Missing::HistoryLost }))));
            } else {
                assert!(ready);
                assert!(stills.public.iter().all(|slot| matches!(slot.state, State::Work(key) if key == id)));
                owner.foreground_unavailable_at(Some(SessionTimeUs(80_000)));
                stills.attach_shared_work(&owner.still_snapshot().bans);
                assert!(stills.public.iter().all(|slot| matches!(slot.state,
                    State::Done(SlotOutcome::Dropped { reason: DropReason::FrameNotApproved }))));
            }
        }
    }

    // Replay the same retained frame with only the delivery order changed.
    #[test]
    fn r17_diag_final_open_ban_order() {
        use super::super::{AdmissionBoundary, Step, scheduling_tests::command_fixture};
        use super::super::super::{context::{FramePolicy, identity::WindowProcess},
            controller::WorkerSession, native::NativeFrame};
        use crate::protocol::{QpcTick, WindowId, ipc::ProcessInstance};
        use std::num::NonZeroU32;

        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let window = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 } };
        for close_first in [true, false] {
            let (mode, mut history) = command_fixture();
            let (_, mut rows, _png) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let owner = FramePolicy::default();
            let mut media = owner.connect_media(Default::default());
            let pixels = fixture_pixels(1);
            let meta = pixels.metadata.clone();
            let (admission, bounds) = meta.retained_source();
            let start = AdmissionBoundary { epoch: admission, qpc: QpcTick(0), time: SessionTimeUs(0) };
            let cutoff = AdmissionBoundary { epoch: admission, qpc: QpcTick(100_000), time: SessionTimeUs(100_000) };
            history.records.push_back(NativeFrame::record(meta.clone().into()));
            let id = add(&mut stills, pixels, false, still_png::Priority::Idle);
            assert!(matches!(stills.copies[&id].stage, WorkStage::Ready(_)));
            assert!(!media.latest().bans.rejects(&meta));
            owner.foreground_unavailable_at(Some(SessionTimeUs(meta.source_t_us.0 - 10)));
            assert!(media.latest().bans.rejects(&meta));
            assert!(!media.latest().bans.closed_prohibition(admission, bounds));
            if close_first { owner.publish(Some(window), meta.source_t_us, start, false); }
            stills.release_history(Step { history: &history, mode: &mode, policy: media.latest(),
                config: worker.config(), admission, now: meta.recv_t_us }, None);
            if !close_first { owner.publish(Some(window), meta.source_t_us, start, false); }
            let bans = &media.latest().bans;
            assert!(!bans.rejects(&meta));
            assert!(history.last_evicted.is_none());
            stills.select_final(cutoff, cutoff, &history, &mode, true);
            assert!(matches!(stills.public.back().unwrap().state, State::Selected(Selected::Retained(key)) if key == id));
            stills.attach_shared_work(bans);
            let result = match &stills.public.back().unwrap().state {
                State::Work(key) if *key == id => "attached",
                State::Done(SlotOutcome::Unavailable { reason: Missing::HistoryLost }) => "history_lost",
                _ => panic!("unexpected Final outcome, close_first={close_first}"),
            };
            let present = stills.copies.contains_key(&id);
            eprintln!("PERF_LAST phase=final_order close_first={close_first} present={present} result={result}");
            assert!(present);
            assert_eq!(result, "attached", "close_first={close_first}");
            // Retention does not authorize publication under a new open ban.
            owner.foreground_unavailable_at(Some(meta.source_t_us));
            stills.attach_shared_work(&media.latest().bans);
            assert!(matches!(stills.public.back().unwrap().state,
                State::Done(SlotOutcome::Dropped { reason: DropReason::FrameNotApproved })));
        }
    }

    #[test]
    fn ram_admission_obeys_category_before_role_and_releases_real_capacity() {
        use still_png::Priority::{Idle, Next, BeforeSeen};
        for (incoming_selected, existing_selected, incoming_priority, victim_priority, evicts) in [
            (false, true, BeforeSeen, Idle, false),
            (true, false, Idle, BeforeSeen, true),
            (false, false, Next, Idle, true),
            (false, false, Next, Next, false),
            (true, true, Next, Idle, true),
            (true, true, Next, Next, false),
        ] {
            let budget = std::rc::Rc::new(readback::Budget::default());
            let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
            let (_, mut rows, _) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let frames: Vec<_> = (0..20).map(|id| add(&mut stills, readback::fixture_pixels_in(id, &pool, &budget),
                existing_selected, victim_priority)).collect();
            let first = readback::fixture_pixels_in(20, &pool, &budget);
            let second = readback::fixture_pixels_in(21, &pool, &budget);
            assert_eq!(pool.used(), 22);
            let incoming = add(&mut stills, first, incoming_selected, incoming_priority);
            assert_eq!(pool.used(), 21);
            assert_eq!(stills.copies[&frames[19]].outcome().is_some(), evicts);
            assert_eq!(stills.copies[&incoming].owns_ram_in(incoming.epoch), evicts);
            add(&mut stills, second, false, Idle);
            assert_eq!(pool.used(), 20);
            assert_eq!(stills.counters.ram_peak, 20);
            drop(stills);
            assert_eq!(pool.used(), 0);
        }
    }

    #[test]
    fn earlier_png_jobs_do_not_consume_or_compete_for_the_replacement_stock() {
        use crate::capture::frame::FrameExtent;
        use still_png::Priority::{Idle, Settled, Next};
        let budget = std::rc::Rc::new(readback::Budget::default());
        let (png, mut rows, mut worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        for (epoch, width, count) in [(1, 8, 3), (2, 12, 2)] {
            let extent = FrameExtent::new(width, 6).unwrap();
            let old = readback::CpuBuffers::new(readback::image_bytes(extent).unwrap()).unwrap_or_else(|e| panic!("{e}"));
            for n in 0..count {
                let mut pixels = readback::fixture_pixels_at(n, &old, &budget, extent);
                pixels.metadata.id.epoch = CaptureEpoch(epoch);
                let id = add(&mut stills, pixels, true, Idle);
                stills.copies.get_mut(&id).unwrap().publish(&png);
            }
            worker.receive_jobs();
            stills.refresh_confirmation();
            stills.clear_history();
            assert_eq!(old.used(), count as usize);
            let released = old.fixture_released();
            drop(old);
            assert!(released());
        }
        // Returning to the original dimensions still creates a distinct pool.
        let current = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let image = |n| {
            let mut pixels = readback::fixture_pixels_in(n, &current, &budget);
            pixels.metadata.id.epoch = CaptureEpoch(3);
            pixels
        };
        assert_eq!(worker.fixture_jobs(), (5, 5));
        for n in 0..19 {
            let id = add(&mut stills, image(n), false, Settled);
            assert!(stills.copies[&id].owns_ram_in(id.epoch));
        }
        let last = add(&mut stills, image(19), false, Settled);
        assert_eq!(current.used(), 20);
        assert_eq!(stills.counters.ram_peak, 20);
        let next = add(&mut stills, image(20), true, Next);
        assert!(stills.copies[&next].owns_ram_in(next.epoch));
        assert!(stills.copies[&last].outcome().is_some());
        assert_eq!(current.used(), 20);
        drop(worker);
        assert_eq!(current.used(), 20);
        drop(stills);
        assert_eq!(current.used(), 0);
    }

    #[test]
    fn mixed_pool_loses_unconfirmed_first_and_uses_consumer_time_for_ties() {
        use still_png::Priority::{Idle, BeforeSeen};
        let budget = std::rc::Rc::new(readback::Budget::default());
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let (_, mut rows, _) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let frames: Vec<_> = (0..20).map(|id| add(&mut stills, readback::fixture_pixels_in(id, &pool, &budget),
            id < 18, if id < 18 { Idle } else { BeforeSeen })).collect();
        stills.copies.get_mut(&frames[18]).unwrap().consumer_at = SessionTimeUs(2_000_000);
        add(&mut stills, readback::fixture_pixels_in(20, &pool, &budget), true, Idle);
        assert!(stills.copies[&frames[18]].outcome().is_some());
        assert!(stills.copies[&frames[19]].outcome().is_none());
        assert!(frames[..18].iter().all(|id| stills.copies[id].outcome().is_none()));
    }

    #[test]
    fn shared_authorization_is_live_and_inflight_unconfirmed_blocks_selected_eviction() {
        use still_png::Priority::{Idle, BeforeSeen};
        let budget = std::rc::Rc::new(readback::Budget::default());
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let (png, mut rows, worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let frames: Vec<_> = (0..20).map(|n| {
            let id = add(&mut stills, readback::fixture_pixels_in(n, &pool, &budget), true, Idle);
            let meta = &stills.copies[&id].metadata;
            stills.public.push_back(Public::new(Trigger::Observe, Role::Image, SessionTimeUs(2_000_000),
                meta.geometry.id, meta.admission, State::Work(id)));
            id
        }).collect();
        let id = frames[19];
        stills.refresh_confirmation();
        assert!(stills.copies[&id].selected);
        assert_eq!(pool.used(), 20);
        stills.copies.get_mut(&id).unwrap().publish(&png);
        assert!(matches!(stills.copies[&id].stage, WorkStage::Encoding(..)));
        stills.public.pop_back();
        stills.refresh_confirmation();
        assert!(!stills.copies[&id].selected);
        let incoming = add(&mut stills, readback::fixture_pixels_in(20, &pool, &budget), true, BeforeSeen);
        assert!(stills.copies[&incoming].outcome().is_some());
        assert!(frames[..19].iter().all(|id| stills.copies[id].outcome().is_none()));
        assert_eq!(pool.used(), 20);
        // The closed ticket must stop counting before the next admission.
        drop(worker);
        assert_eq!(pool.used(), 19);
        let next = add(&mut stills, readback::fixture_pixels_in(21, &pool, &budget), false, Idle);
        assert!(stills.copies[&id].outcome().is_some());
        assert!(stills.copies[&next].owns_ram_in(next.epoch));
        assert_eq!(pool.used(), 20);
    }

    #[test]
    fn r17_scroll_248_retention_and_certification() {
        scroll_history(false);
    }

    #[test]
    #[ignore = "allocates the 22-buffer 4K CPU stock"]
    fn r17_scroll_248_4k() {
        scroll_history(true);
    }

    fn scroll_history(large: bool) {
        use super::super::{Step, scroll::Scroll, scheduling_tests::command_fixture};
        use super::super::super::{context::FramePolicy, controller::WorkerSession, native::NativeFrame};
        use crate::capture::frame::FrameExtent;
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let extent = if large { FrameExtent::new(3840, 2160) } else { FrameExtent::new(8, 6) }.unwrap();
        let pool = readback::CpuBuffers::new(readback::image_bytes(extent).unwrap())
            .unwrap_or_else(|e| panic!("{e}"));
        let budget = std::rc::Rc::new(readback::Budget::default());
        let (mut mode, mut history) = command_fixture();
        mode.refresh_numerator = Some(60);
        mode.refresh_denominator = Some(std::num::NonZeroU32::MIN);
        let (_, mut rows, _png) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let owner = FramePolicy::default();
        let policy = owner.still_snapshot();
        let end = SessionTimeUs(12_220_389);
        let mut peak = 0;
        // Last pre-motion source and scroll end from #248. Earlier frames
        // are synthetic. Extend the burst as ticks arrive.
        for n in 0..=23_u64 {
            let at = SessionTimeUs(12_017_265 - (23 - n as i64) * 40_000);
            let mut pixels = readback::fixture_pixels_at(254 + n, &pool, &budget, extent);
            pixels.metadata.source_t_us = at;
            pixels.metadata.recv_t_us = at;
            let admission = pixels.metadata.admission;
            if n == 0 {
                let mut burst = Scroll::fixture(&pixels.metadata);
                burst.next = Selected::Waiting;
                stills.scrolls.push(burst);
            }
            stills.scrolls[0].end = end.min(SessionTimeUs(at.0 + 300_000));
            history.records.push_back(NativeFrame::record(pixels.metadata.clone().into()));
            let id = add(&mut stills, pixels, false, still_png::Priority::Idle);
            peak = peak.max(pool.used());
            stills.release_history(Step { history: &history, mode: &mode, policy: &policy,
                config: worker.config(), admission, now: at }, Some(at));
            assert!(matches!(stills.copies[&id].stage, WorkStage::Ready(_)));
        }
        let source = &history.records.back().unwrap().metadata;
        assert_eq!(source.id.sequence.0, 277);
        assert!(peak < readback::BURST_IMAGES);
        let admission = source.admission;
        let id = source.id;
        let step = Step { history: &history, mode: &mode, policy: &policy, config: worker.config(),
            admission, now: SessionTimeUs(12_048_436) };
        stills.release_history(step, Some(SessionTimeUs(12_048_436)));
        assert!(stills.copies.contains_key(&id));
        let interval = super::super::Interval { geometry: source.geometry.id, admission,
            capture: id.epoch, elevated: false };
        let pair = super::super::super::still_time::preceding(&history, interval,
            super::super::super::still_time::Adjustment::provider(SessionTimeUs(12_048_436)), (60, 1));
        for selected in [pair.before, pair.seen] { assert_eq!(selected.unwrap().metadata.id, id); }
        for offset in 0..3 {
            let mut pixels = readback::fixture_pixels_at(278 + offset, &pool, &budget, extent);
            let at = SessionTimeUs(end.0 + offset as i64);
            pixels.metadata.source_t_us = at;
            pixels.metadata.recv_t_us = at;
            let mut frame = NativeFrame::record(pixels.metadata.clone().into());
            frame.sampled_revision = Some(1);
            frame.change = Some(0.0);
            history.records.push_back(frame);
            add(&mut stills, pixels, false, still_png::Priority::Idle);
        }
        let first = history.records[25].metadata.id;
        let now = SessionTimeUs(end.0 + 500_001);
        let step = || Step { history: &history, mode: &mode, policy: &policy,
            config: worker.config(), admission, now };
        stills.scroll_step(&history, now, Some(end));
        stills.refresh_confirmation();
        stills.release_history(step(), Some(end));
        assert!(stills.public.is_empty());
        assert!(stills.copies.contains_key(&first));
        stills.scroll_step(&history, now, Some(now));
        stills.settle_step(step(), Some(interval), Some(now));
        assert!(matches!(stills.public[0].state, State::Selected(Selected::Retained(frame)) if frame == first));
        assert!(matches!(stills.public[1].state, State::Settling(_)));
        stills.settle_step(step(), Some(interval), Some(SessionTimeUs(now.0 + 1)));
        assert!(matches!(stills.public[1].state, State::Selected(Selected::Retained(frame)) if frame == first));
        eprintln!("PERF_LAST phase=scroll_248 large={large} peak={peak} kept={} next={} settled={}",
            id.sequence.0, first.sequence.0, first.sequence.0);
    }

    #[test]
    fn closing_input_preserves_completed_scroll_and_excludes_a_burst_ending_at_cutoff() {
        use super::super::{FrameHistory, scroll::Scroll};
        use crate::{protocol::QpcTick, session::AdmissionBoundary};
        let history = FrameHistory {
            records: Default::default(), last_evicted: None, change_revision: 0,
            #[cfg(feature = "dev-log")] metadata_compactions: 0,
        };
        for stopping in [false, true] {
            let (_, mut rows, _worker) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let frame = fixture_pixels(1);
            let cutoff = AdmissionBoundary { epoch: frame.metadata.admission, qpc: QpcTick(60_000),
                time: SessionTimeUs(60_000) };
            stills.receipt = cutoff.time;
            stills.scrolls.push(Scroll::fixture(&frame.metadata));
            stills.close_selection(cutoff, DropReason::AdmissionClosedBeforeSelection);
            assert!(stills.public.is_empty());
            assert_eq!(stills.scrolls.len(), 1);
            stills.finish_scroll_prefix(&history, cutoff.time, stopping);
            stills.close_selection(cutoff, DropReason::AdmissionClosedBeforeSelection);
            assert!(matches!(&stills.public[0].state,
                State::Selected(Selected::Retained(next)) if *next == frame.metadata.id));
            assert_eq!(stills.public[0].closed_selection.map(|(prefix, _)| prefix.time), Some(cutoff.time));
            assert!(matches!(stills.public[1].state, State::Done(SlotOutcome::Dropped { .. })));

            let mut active = Scroll::fixture(&frame.metadata);
            active.end = cutoff.time;
            stills.scrolls.push(active);
            stills.finish_scroll_prefix(&history, cutoff.time, stopping);
            assert!(stills.scrolls.is_empty());
            assert_eq!(stills.public.len(), 4);
            for slot in stills.public.iter().skip(2) {
                assert!(matches!((&slot.state, stopping),
                    (State::Done(SlotOutcome::Dropped { reason: DropReason::StopBeforeScrollEnd }), true)
                    | (State::Done(SlotOutcome::Dropped { reason: DropReason::PauseBeforeScrollEnd }), false)));
            }
        }
    }

    #[test]
    fn approved_scroll_protects_pixels_before_end_certification_without_publishing() {
        let budget = std::rc::Rc::new(readback::Budget::default());
        let (png, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let id = add(&mut stills, readback::fixture_pixels_in(1, &pool, &budget), false, still_png::Priority::Next);
        stills.scrolls.push(super::super::scroll::Scroll::fixture(&stills.copies[&id].metadata));
        stills.refresh_confirmation();
        assert!(stills.copies[&id].selected);
        assert_eq!(stills.copies[&id].consumer_at, stills.scrolls[0].end);
        assert!(stills.copies[&id].publication.is_none());
        stills.copies.get_mut(&id).unwrap().publish(&png);
        assert!(matches!(stills.copies[&id].stage, WorkStage::Ready(_)));
        stills.scrolls.clear();
        stills.refresh_confirmation();
        assert!(!stills.copies[&id].selected);
        assert_eq!(stills.copies[&id].priority, still_png::Priority::Idle);
    }

    #[test]
    fn one_submission_survives_rotation_and_late_roles_in_both_orders() {
        for copied_first in [false, true] {
            let (png, mut rows, mut worker) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let pixels = fixture_pixels(1);
            let meta = pixels.metadata.clone();
            let id = meta.id;
            let slot = |trigger, role| Public::new(trigger, role, meta.source_t_us,
                meta.geometry.id, meta.admission, State::Selected(Selected::Retained(id)));
            stills.remember(meta.clone().into());
            let mut input = Some(pixels);
            if copied_first { stills.receive_copy(id, Ok(input.take().unwrap())); }
            stills.public.push_back(slot(Trigger::Next, Role::Image));
            let history = super::super::FrameHistory::default();
            let step = |stills: &mut Stills| stills.work(&history, &Default::default(), &png, SessionTimeUs(100_000));
            step(&mut stills);
            stills.clear_history();
            if let Some(copy) = input {
                worker.receive_jobs();
                assert_eq!(worker.fixture_jobs(), (0, 0));
                stills.receive_copy(id, Ok(copy));
                step(&mut stills);
            }
            worker.receive_jobs();
            assert_eq!(worker.fixture_jobs(), (1, 1));
            stills.public.push_back(slot(Trigger::PreAction, Role::Seen));
            stills.public.push_back(slot(Trigger::PreAction, Role::Before));
            stills.public.pop_front();
            step(&mut stills);
            assert_eq!(worker.fixture_incoming(), 1, "Seen and Before form one promotion");
            worker.receive_jobs();
            assert_eq!(worker.fixture_jobs(), (1, 1));
            stills.public.clear();
            step(&mut stills);
            assert_eq!(stills.copies[&id].priority, still_png::Priority::Idle);
            stills.public.push_back(slot(Trigger::PreMotion, Role::Before));
            step(&mut stills);
            assert_eq!(worker.fixture_incoming(), 0, "RAM demotion cannot reissue a promotion");
            assert_eq!(worker.fixture_take_before(), id);
            step(&mut stills);
            assert!(stills.public.is_empty());
            assert!(matches!(stills.copies[&id].outcome(),
                Some((SlotOutcome::Dropped { reason: DropReason::Png(still_png::Dropped::Capacity) }, false))));
            stills.public.push_back(slot(Trigger::Observe, Role::Image));
            step(&mut stills);
            worker.receive_jobs();
            assert!(stills.public.is_empty());
            assert_eq!(worker.fixture_jobs(), (1, 0));
        }
    }

    #[test]
    fn scroll_and_action_share_one_png_and_its_completed_result() {
        use crate::package::metadata::{AttemptLayout, PngCounters};
        use super::super::super::controller::WorkerSession;
        let root = std::env::temp_dir().join(format!("screen-fix-shared-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let (png, mut rows, mut worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let mut counters = PngCounters::default();
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let pixels = readback::fixture_pixels_in(1, &pool, &Default::default());
        let meta = pixels.metadata.clone();
        let id = meta.id;
        let slot = |role| Public::new(Trigger::PreAction, role, meta.recv_t_us,
            meta.geometry.id, meta.admission, State::Selected(Selected::Retained(id)));
        let work = |stills: &mut Stills| stills.work(&Default::default(), &Default::default(), &png, meta.recv_t_us);
        stills.remember(meta.clone().into());
        stills.scrolls.push(super::super::scroll::Scroll::fixture(&meta));
        stills.public.push_back(slot(Role::Before));
        stills.public.push_back(slot(Role::Seen));
        work(&mut stills);
        assert_eq!(worker.fixture_incoming(), 0);
        stills.receive_copy(id, Ok(pixels));
        work(&mut stills);
        stills.public.pop_back();
        stills.scrolls.clear();
        work(&mut stills);
        assert_eq!(worker.fixture_incoming(), 1);
        assert_eq!(pool.used(), 1);
        worker.fixture_step(&layout, &session, &mut counters);
        assert_eq!(pool.used(), 0);
        work(&mut stills);
        assert!(matches!(stills.copies[&id].outcome(), Some((SlotOutcome::Saved { .. }, false))));
        stills.public.push_back(slot(Role::Seen));
        work(&mut stills);
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(stills.public.is_empty());
        assert_eq!(worker.fixture_jobs(), (1, 0));
        assert_eq!((counters.new_images, counters.deduplicated_jobs), (1, 0));
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Run explicitly on Windows. Known raw frames exercise the actual native
    /// leases, D3D readback, shared private work and one preallocated RAM pool.
    /// This does not substitute for WGC/trigger or video-mode acceptance.
    #[test]
    #[ignore = "requires Windows D3D hardware and about 650 MB of raw resources"]
    fn twenty_native_frames_reach_private_ram_in_one_second() {
        use std::{sync::Arc, thread};
        use windows::Win32::{Foundation::HMODULE, Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, ID3D11Device},
            Dxgi::{IDXGIAdapter, Common::DXGI_FORMAT_B8G8R8A8_UNORM},
        }};
        use super::super::super::{com_apartment, pixels, readback::{self, BURST_IMAGES, GPU_IMAGES}};
        use crate::capture::frame::FrameExtent;
        let _apartment = com_apartment().unwrap_or_else(|error| panic!("{error}"));
        let mut device: Option<ID3D11Device> = None;
        unsafe {
            D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None).unwrap();
        }
        let device = device.unwrap();
        let extent = FrameExtent::new(3000, 2000).unwrap();
        let budget = std::rc::Rc::new(readback::Budget::default());
        let mut images = NativeImages::new(&device, extent, &budget).unwrap_or_else(|error| panic!("{error}"));
        let source = pixels::texture(&device, 3000, 2000, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(images.allocation_bytes(), 4 * readback::image_bytes(extent).unwrap() as u64);
        let mut readbacks = readback::Readbacks::new(std::rc::Rc::clone(&budget));
        let (_, mut rows, _png_worker) = still_png::Worker::new(1);
        let (_requests, mut observations) = Stills::new(rows.remove(0), Default::default());
        let (output, mut incoming) = super::super::super::readback_selection::inputs(Default::default());
        readbacks.output = Some(output);
        let mut history = super::super::FrameHistory::default();
        let mut service = |images: &mut NativeImages, observations: &mut Stills, readbacks: &mut readback::Readbacks| {
            readbacks.poll(images, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            readbacks.queue_oldest(&device, images).unwrap_or_else(|e| panic!("{e}"));
            while let Ok(super::super::super::readback_selection::Message::Still(stamp, result, _)) = incoming.frames.try_recv() {
                observations.receive_copy(stamp.id, result);
            }
        };
        let mut retained = Vec::new();
        let mut expected = Vec::new();
        let mut payload = vec![0_u8; readback::image_bytes(extent).unwrap()];
        let start = Instant::now();
        for index in 0..BURST_IMAGES {
            let scheduled = start + Duration::from_millis(index as u64 * 50);
            while Instant::now() < scheduled {
                service(&mut images, &mut observations, &mut readbacks);
                thread::sleep(Duration::from_millis(1));
            }
            for pixel in payload.chunks_exact_mut(4) { pixel.copy_from_slice(&[index as u8, 17, 93, 255]); }
            unsafe { images.context().UpdateSubresource(&source, 0, None, payload.as_ptr().cast(), 3000 * 4, 0); }
            let texture = images.copy(&source, None).unwrap_or_else(|error| panic!("{error}")).expect("native transfer queue pressure");
            let mut metadata = fixture_pixels(index as u64).metadata;
            metadata.extent = extent;
            metadata.geometry.bounds = crate::protocol::PhysicalRect::new(0, 0, 3000, 2000).unwrap();
            let id = metadata.id;
            expected.push((id, metadata.source_t_us, blake3::hash(&payload)));
            let metadata = Arc::new(metadata);
            observations.remember(metadata.clone());
            history.records.push_back(super::super::NativeFrame::record(metadata.clone()));
            images.remember(texture, metadata);
            retained.push(id);
            service(&mut images, &mut observations, &mut readbacks);
            assert!(images.allocation_bytes() == GPU_IMAGES as u64 * payload.len() as u64);
        }
        assert!(start.elapsed() <= Duration::from_secs(1),
            "fixture generation itself exceeded one second; the throughput run is inconclusive");
        let limit = start + Duration::from_secs(5);
        while retained.iter().any(|id| !matches!(observations.copies[id].stage, WorkStage::Ready(_))) {
            assert!(Instant::now() < limit, "readback failed to drain");
            service(&mut images, &mut observations, &mut readbacks);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(retained.len(), BURST_IMAGES);
        assert_eq!(images.cpu.used(), BURST_IMAGES);
        for (frame, (id, source_time, digest)) in retained.iter().zip(expected) {
            assert_eq!(*frame, id);
            let work = &observations.copies[frame];
            assert_eq!(work.metadata.source_t_us, source_time);
            assert!(work.publication.is_none());
            let WorkStage::Ready(ready) = &work.stage else { panic!("private pixels were published or lost"); };
            assert_eq!(blake3::hash(ready.bgra()), digest);
        }
        // The original selectors cross from recent GPU history into spilled
        // RAM with the exact IDs and original source times, without a new copy.
        let meta = &observations.copies[&retained[6]].metadata;
        let interval = super::super::super::still_time::Interval { geometry: meta.geometry.id,
            capture: meta.id.epoch, admission: meta.admission, elevated: false };
        let adjustment = super::super::super::still_time::Adjustment::from_receipt(SessionTimeUs(300_001), None).unwrap();
        let pair = super::super::super::still_time::preceding(&history, interval, adjustment, (60, 1));
        let Selected::Retained(before) = observations.retain(pair.before) else { panic!("lost spilled before"); };
        let Selected::Retained(seen) = observations.retain(pair.seen) else { panic!("lost spilled seen"); };
        assert_eq!(before, retained[6]);
        assert_eq!(seen, retained[5]);
        assert_eq!(images.cpu.used(), 20);
        observations.copies.get_mut(&before).unwrap().drop_payload(DropReason::RetentionLowerPriority);
        let pair = super::super::super::still_time::preceding(&history, interval, adjustment, (60, 1));
        assert_eq!(pair.before.unwrap().metadata.id, retained[6]);
        let Selected::Retained(lost) = observations.retain(pair.before) else { panic!("lost tombstone"); };
        assert!(observations.copies[&lost].outcome().is_some());
        observations.clear_history();
        history.records.clear();
        drop(retained);
        images.clear_history();
        assert_eq!(images.cpu.used(), 0);
        // Even the first native source starts transferring without an input event.
        for index in 100..108_u64 {
            let limit = Instant::now() + Duration::from_secs(3);
            while images.free_destinations() == 0 {
                assert!(Instant::now() < limit, "spill could not free a native destination");
                service(&mut images, &mut observations, &mut readbacks);
                thread::sleep(Duration::from_millis(1));
            }
            for pixel in payload.chunks_exact_mut(4) { pixel.copy_from_slice(&[index as u8, 17, 93, 255]); }
            unsafe { images.context().UpdateSubresource(&source, 0, None, payload.as_ptr().cast(), 3000 * 4, 0); }
            let texture = images.copy(&source, None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let mut metadata = fixture_pixels(index).metadata;
            metadata.extent = extent;
            metadata.geometry.bounds = crate::protocol::PhysicalRect::new(0, 0, 3000, 2000).unwrap();
            let metadata = Arc::new(metadata);
            history.records.push_back(super::super::NativeFrame::record(metadata.clone()));
            observations.remember(metadata.clone());
            images.remember(texture, metadata);
            service(&mut images, &mut observations, &mut readbacks);
            if index == 100 {
                assert!(readbacks.has_pending());
                assert_eq!(images.free_destinations(), GPU_IMAGES);
            }
        }
        let frame = &history.records[1];
        let Selected::Retained(late) = observations.retain(Ok(frame)) else { panic!("spill lost late event"); };
        let deadline = Instant::now() + Duration::from_secs(3);
        while readbacks.has_pending() || images.oldest_native().is_some() {
            assert!(Instant::now() < deadline);
            service(&mut images, &mut observations, &mut readbacks);
        }
        let WorkStage::Ready(ready) = &observations.copies[&late].stage else { panic!("late frame lost") };
        assert!(ready.bgra().chunks_exact(4).all(|p| p == [101, 17, 93, 255]));
        assert_eq!(ready.metadata.source_t_us, SessionTimeUs(5_050_000));
        observations.clear_history();
        images.clear_history();
        // Real external Arc consumers (video timeline waiting) prevent reuse
        // even after every still alias relinquishes the same source.
        let mut video_aliases = Vec::new();
        for index in 200..204 {
            let texture = images.copy(&source, None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            video_aliases.push(Arc::clone(&texture));
            images.remember(texture, fixture_pixels(index).metadata.into());
            images.release_oldest();
        }
        assert_eq!(images.free_destinations(), 0);
        assert!(images.copy(&source, None).unwrap_or_else(|e| panic!("{e}")).is_none());
        video_aliases.pop();
        assert!(images.free_destinations() > 0);
    }

}

#[cfg(test)]
#[path = "burst_acceptance.rs"]
mod burst_acceptance;

#[cfg(test)]
mod packet_tests {
    use super::*;
    use super::super::{PUBLIC_SLOTS, slot::Public, still_rows::StillJournal};

    // Keep registrations flowing, then leave the writer idle for exactly one
    // CPU pass. Both modes use the same shared frame outcome and actual FIFO.
    fn burst(n: usize, single: bool) -> Vec<i64> {
        let (mut lanes, mut journal) = StillJournal::new(1, Default::default());
        let (_, mut owner) = Stills::new(lanes.remove(0), Default::default());
        let meta = readback::fixture_pixels(7).metadata;
        let id = meta.id;
        for i in 0..n {
            owner.receipt = SessionTimeUs(100 + i as i64);
            let mut slot = Public::new(Trigger::Settled, Role::Image, owner.receipt,
                meta.geometry.id, meta.admission, State::Selected(Selected::Retained(id)));
            slot.settled_confirmed_t_us = Some(SessionTimeUs(850_000));
            owner.push_public(slot);
            journal.register_test_rows();
        }
        owner.remember(meta.into());
        owner.copies.get_mut(&id).unwrap().stage = WorkStage::Done {
            outcome: SlotOutcome::Saved { image: Some("images/shared.png".into()), deduplicated: false },
            withdrawn: false,
        };
        owner.attach_shared_work(&Default::default());
        owner.advance_slots();
        if single {
            while let Some(mut slot) = owner.public.pop_front() {
                let State::Done(outcome) = &slot.state else { panic!("unfinished shared slot") };
                let ticket = slot.reservation.take().unwrap();
                ticket.finish(slot.row(outcome, &mut owner.drop_log));
            }
        } else {
            owner.finish_rows();
            assert!(owner.public.is_empty());
            assert_eq!(owner.rows.updates().counts().depth, 1);
            owner.finish_rows();
            assert_eq!(owner.rows.updates().counts().depth, 1);
        }
        journal.take_test_rows().into_iter().map(|row| {
            assert_eq!(row["file"], "images/shared.png");
            assert_eq!(row["frame_obs_id"], 7);
            assert_eq!(row["settled_confirmed_t_us"], 850_000);
            row["trigger_t_us"].as_i64().unwrap()
        }).collect()
    }

    #[test]
    fn r17_stills_packet_six_groups() {
        let mut lost = 0;
        for n in [25, 13, 32, 17, 15, 11] {
            let old = burst(n, true);
            let packet = burst(n, false);
            assert_eq!(packet, (100..100+n as i64).collect::<Vec<_>>());
            assert_eq!(old.as_slice(), &packet[n-10..]);
            lost += n-old.len();
            eprintln!("PERF_LAST phase=stills_packet offered={n} single={} packet={}", old.len(), packet.len());
        }
        assert_eq!(lost, 53);
    }

    #[test]
    fn r17_stills_packet_limits() {
        for n in [1, 9, 10, 11, PUBLIC_SLOTS] {
            assert_eq!(burst(n, false), (100..100+n as i64).collect::<Vec<_>>());
        }
    }

    #[test]
    fn r17_stills_packet_mixed_and_drain() {
        for stopping in [false, true] {
            let (mut lanes, mut journal) = StillJournal::new(1, Default::default());
            let (_, mut owner) = Stills::new(lanes.remove(0), Default::default());
            let meta = readback::fixture_pixels(1).metadata;
            for i in 0..24 {
                owner.receipt = SessionTimeUs(100+i);
                let trigger = [Trigger::Next, Trigger::Settled, Trigger::Observe][i as usize % 3];
                let state = if i == 1 { State::settling(SessionTimeUs(101)) } else { State::dropped(DropReason::CaptureFailed) };
                owner.push_public(Public::new(trigger, Role::Image, owner.receipt,
                    meta.geometry.id, meta.admission, state));
                journal.register_test_rows();
            }
            assert_eq!(owner.finish_rows(), SessionTimeUs(101));
            assert_eq!(owner.rows.updates().counts().depth, 1);
            assert_eq!(owner.public.len(), 1);
            owner.expire_drain(stopping);
            owner.finish_rows();
            assert_eq!(owner.rows.updates().counts().depth, 2);
            let rows = journal.take_test_rows();
            assert_eq!(rows.len(), 24);
            for (i,row) in rows.iter().enumerate() {
                assert_eq!(row["trigger_t_us"], 100+i as u64);
                assert_eq!(row["trigger"], ["next","settled","observe"][i%3]);
            }
            assert_eq!(rows[1]["reason"], if stopping { "stop_drain_deadline" } else { "pause_drain_deadline" });
        }
    }
}

#[cfg(test)]
#[path = "settled_comparison.rs"]
mod settled_comparison;
