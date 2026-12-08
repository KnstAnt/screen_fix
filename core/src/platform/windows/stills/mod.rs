//! Native observation selection runs only on the capture owner.
//!
//! - `slot`: public slots and the still rows they write;
//! - `private`: private openings, held until their action is approved;
//! - `scroll`: scroll bursts;
//! - `settle`: the quiet tracker of settling slots;
//! - `work`: the shared readback and PNG work of held frames.

mod diagnostics;
mod private;
mod scroll;
mod settle;
mod slot;
mod work;
mod deadlines;

#[cfg(test)]
use std::time::Instant;

use std::{
    collections::VecDeque,
    sync::{Arc, atomic::{AtomicI64, Ordering}, mpsc::{SyncSender, sync_channel}},
};

use crate::{
    capture::{frame::FrameMetadata, observation::ProvisionalInputObservation, save::{SaveKind, SaveObservation}},
    config::ResolvedCaptureConfig,
    package::metadata::MonitorCapture,
    protocol::{AdmissionEpoch, FrameId, GeometryId, SessionTimeUs, ipc::{ForegroundAtReceipt, elevated::VisitBinding}},
    session::AdmissionBoundary,
};

use super::{
    context::{ELEVATED_FRAME_WAIT_US, FrameApproval, FramePolicy, PointerLink},
    native::{Holds, NativeFrame, NativeImages},
    pipeline::{Wake, channel}, readback, still_png, still_rows,
    still_time::{self, Interval, Missing},
};

pub(super) use work::FrameWork;

pub(super) use private::{EarlyRows, Permission, trigger_rows};
pub(super) use slot::{DropReason, Role, StillRow, Trigger, fallback_row, save_slot};
#[cfg(test)]
pub(super) use slot::tests::saved_row;

use private::{Opening, Private, PrivateSelection};
use scroll::{MAX_SCROLLS, Scroll};
use settle::Quiet;
use slot::{DropLog, Public, Selected, SlotOutcome, State};

const PRIVATE_SLOTS: usize = 128;
const CHANNEL: usize = 64;
/// Confirmed saves queued for this owner; one step drains at most this many.
const SAVE_QUEUE: usize = readback::BURST_IMAGES;
const PUBLIC_SLOTS: usize = 128;
const NEXT_US: i64 = 1_000_000;
const SETTLED_US: i64 = 10_000_000;
const OBSERVE_US: i64 = 2_000_000;

pub(super) struct Rest {
    pub reservation: still_rows::Reservation,
    pub at: SessionTimeUs,
    pub admission: AdmissionEpoch,
    pub geometry: GeometryId,
    pub proof: ForegroundAtReceipt,
    pub visit: Option<VisitBinding>,
    pub pointer: Option<PointerLink>,
}

pub(super) struct Save {
    pub reservation: still_rows::Reservation,
    pub confirmation: SaveObservation,
    pub geometry: GeometryId,
    pub admission: AdmissionEpoch,
    pub proof: ForegroundAtReceipt,
    pub visit: Option<VisitBinding>,
}

enum Command {
    Opening(Opening),
    Rest(Rest),
}

impl Command {
    /// A delayed scroll tick may not be overtaken by another tick of that
    /// stream. Rest observations share quiet-state dependencies with all inputs.
    fn blocks(&self, later: &Self) -> bool {
        use crate::capture::observation::ProvisionalInputKind::Scroll;
        match (self, later) {
            (Self::Rest(_), _) | (_, Self::Rest(_)) => true,
            (Self::Opening(old), Self::Opening(new)) => match (old.request.kind, new.request.kind) {
                (Scroll { axis: a }, Scroll { axis: b }) => a == b && old.request.device == new.request.device,
                _ => false,
            },
        }
    }
}

/// The input owner's progress, read by the still owner at each step.
#[derive(Default)]
struct Signals {
    notifications: std::sync::OnceLock<super::pipeline::Notify>,
    /// The latest input activity; it postpones the next observe still.
    last_activity: AtomicI64,
    /// The input certification prefix (`Requests::input_progress`).
    input_before: AtomicI64,
    /// The latest approved action; it restarts the quiet run.
    last_action: AtomicI64,
}

/// Single decision sender; wake follows both publication and disconnection.
pub(super) struct DecisionSender {
    send: Option<SyncSender<Permission>>,
    signals: Arc<Signals>,
    owner: Arc<Wake>,
}
impl DecisionSender {
    pub fn try_send(&self, permission: Permission) -> Result<(), std::sync::mpsc::TrySendError<Permission>> {
        let result = self.send.as_ref().expect("live decision sender").try_send(permission);
        self.notify();
        result
    }
    fn notify(&self) {
        if let Some(notify) = self.signals.notifications.get() { notify.publish(super::pipeline::Event::Input); }
        self.owner.publish();
    }
}
impl Drop for DecisionSender {
    fn drop(&mut self) { drop(self.send.take()); self.notify(); }
}

#[derive(Clone)]
pub(super) struct Requests {
    send: channel::Sender<Command>,
    saves: channel::Sender<Save>,
    signals: Arc<Signals>,
    owner: Arc<Wake>,
}

impl Requests {
    pub fn connect_notifications(&self, notifications: super::pipeline::Notify) {
        let _ = self.signals.notifications.set(notifications);
    }
    fn notify(&self) {
        if let Some(notifications) = self.signals.notifications.get() {
            notifications.publish(super::pipeline::Event::Input);
        }
        // Preserve the direct old wake until pending-state consumers migrate in E4.
        self.owner.publish();
    }

    pub fn open(&self, request: ProvisionalInputObservation, visit: Option<VisitBinding>) -> Option<DecisionSender> {
        let (decision, resolved) = sync_channel(1);
        #[cfg(feature = "dev-log")]
        let dispatched_session_us = super::clock::qpc().ok().and_then(crate::devlog::session_us);
        let opening = Command::Opening(Opening { request, visit, decision: resolved, dispatched: std::time::Instant::now(),
            #[cfg(feature = "dev-log")]
            dispatched_session_us,
        });
        if !self.post(&self.send, opening) { return None; }
        Some(DecisionSender { send: Some(decision), signals: self.signals.clone(), owner: self.owner.clone() })
    }

    pub fn input_progress(&self, before: SessionTimeUs) {
        self.signals.input_before.fetch_max(before.0, Ordering::Release);
        self.notify();
    }

    pub fn action(&self, at: SessionTimeUs) {
        self.signals.last_action.fetch_max(at.0, Ordering::Release);
        self.notify();
    }

    pub fn activity(&self, at: SessionTimeUs) {
        self.signals.last_activity.fetch_max(at.0, Ordering::Release);
        self.notify();
    }

    pub fn confirmed_save(&self, save: Save) -> bool {
        self.post(&self.saves, save)
    }

    pub fn pointer_rest(&self, rest: Rest) {
        self.post(&self.send, Command::Rest(rest));
    }

    fn post<T>(&self, sender: &channel::Sender<T>, packet: T) -> bool {
        if matches!(sender.send_counted(packet, |_| ()), channel::Delivery::Closed) { return false; }
        // The channel woke its bound owner. Also notify the capture dispatcher
        // so native/monitor waits observe the existing Input readiness reason.
        if let Some(notifications) = self.signals.notifications.get() {
            notifications.publish(super::pipeline::Event::Input);
        }
        true
    }
}

/// The observe timer: an idle still of a changed screen, at most once per
/// `OBSERVE_US` and not before `OBSERVE_US` after the latest input activity.
struct Observer {
    activity: SessionTimeUs,
    at: SessionTimeUs,
    frame: Option<FrameId>,
    /// The interval and source time of the latest changed frame.
    change: Option<(Interval, SessionTimeUs)>,
}

impl Observer {
    /// Forget the observed frame and the latest change.
    fn reset(&mut self) {
        self.frame = None;
        self.change = None;
    }
}

/// The inputs of one owner step.
#[derive(Clone, Copy)]
struct Step<'a> {
    images: &'a NativeImages,
    mode: &'a MonitorCapture,
    policy: &'a FramePolicy,
    config: &'a ResolvedCaptureConfig,
    admission: AdmissionEpoch,
    now: SessionTimeUs,
}

impl Step<'_> {
    /// The current capture interval under `approval`.
    fn interval(&self, approval: &FrameApproval) -> Interval {
        Interval::approved(self.mode.geometry.id, self.mode.capture_epoch, self.admission, approval)
    }
}

pub(super) struct Stills {
    #[cfg(test)]
    fixture_drain_wait: Option<Box<dyn FnMut(Instant, Instant)>>,

    again: bool,
    input: channel::Receiver<Command>,
    rows: still_rows::Rows,
    receipt: SessionTimeUs,
    saves: channel::Receiver<Save>,
    deferred: VecDeque<Command>,
    deferred_saves: VecDeque<Save>,
    rejected_commands: u64,
    rejected_saves: u64,
    signals: Arc<Signals>,
    seen_action: SessionTimeUs,
    observer: Observer,
    scrolls: Vec<Scroll>,
    holds: Holds,
    pending: VecDeque<Private>,
    public: VecDeque<Public>,
    start: Option<Public>,
    quiet: Quiet,
    /// Development log of dropped slots (`dev-log` only).
    drop_log: DropLog,
    diagnostics: diagnostics::Diagnostics,
    pub counters: crate::package::metadata::StillBufferCounters,
    retire_before: Option<SessionTimeUs>,
}

/// Keep admitted work when the old owner budget is full. Dropping an
/// incoming save releases its original reservation with its original fallback.
fn receive_pending<T>(input: &mut channel::Receiver<T>, pending: &mut VecDeque<T>, limit: usize) -> u64 {
    let mut rejected = 0;
    for _ in 0..channel::CAPACITY {
        let Ok(packet) = input.try_recv() else { break; };
        if pending.len() < limit { pending.push_back(packet); } else { rejected += 1; }
    }
    rejected
}

impl Stills {
    pub fn new(rows: still_rows::Rows, budget: Arc<readback::Budget>) -> (Requests, Self) {
        let owner = Arc::new(Wake::default());
        owner.bind();
        let (send, input) = channel::channel(owner.clone());
        let (save_send, saves) = channel::channel(owner.clone());
        let signals = Arc::new(Signals::default());
        let observer = Observer { activity: SessionTimeUs(0), at: SessionTimeUs(OBSERVE_US), frame: None, change: None };
        (Requests { send, saves: save_send, signals: Arc::clone(&signals), owner },
         Self { #[cfg(test)] fixture_drain_wait: None, again: false, input, rows, receipt: SessionTimeUs(0), saves, deferred: VecDeque::new(), deferred_saves: VecDeque::new(), rejected_commands: 0, rejected_saves: 0, signals,
             seen_action: SessionTimeUs(0), observer, scrolls: Vec::with_capacity(MAX_SCROLLS), holds: Holds::new(budget),
             pending: VecDeque::with_capacity(PRIVATE_SLOTS), public: VecDeque::with_capacity(PUBLIC_SLOTS), start: None,
             quiet: Quiet::default(), drop_log: DropLog::default(), diagnostics: Default::default(), counters: Default::default(), retire_before: None })
    }

    pub fn receive_inputs(&mut self) {
        self.rejected_commands = self.rejected_commands.saturating_add(receive_pending(&mut self.input, &mut self.deferred, CHANNEL));
        self.rejected_saves = self.rejected_saves.saturating_add(receive_pending(&mut self.saves, &mut self.deferred_saves, SAVE_QUEUE + 1));
    }

    pub fn arm_start(&mut self, boundary: AdmissionBoundary, geometry: GeometryId) {
        let mut start = Public::new(Trigger::Start, Role::Image, boundary.time, geometry, boundary.epoch,
            State::Selected(Selected::Waiting));
        start.reservation = self.rows.reserve_public(boundary.time, start.fallback(DropReason::StartFrameUnavailable));
        if start.reservation.is_some() {
            self.start = Some(start);
        }
    }

    pub fn step(
        &mut self, images: &NativeImages, mode: &MonitorCapture, policy: &FramePolicy,
        config: &ResolvedCaptureConfig, admission: AdmissionEpoch, now: SessionTimeUs,
    ) {
        self.again = false;
        let step = Step { images, mode, policy, config, admission, now };
        let input_before = SessionTimeUs(self.signals.input_before.load(Ordering::Acquire));
        self.receive_inputs();
        self.receipt = self.receipt.max(now);
        let action = SessionTimeUs(self.signals.last_action.load(Ordering::Acquire));
        if action > self.seen_action && action <= now {
            self.seen_action = action;
            self.quiet.invalidate(action);
        }
        self.start_step(images, self.receipt);
        self.drain_saves(step);
        let openings_drained = self.drain_commands(step);
        self.select_private(images, now);
        self.resolve_private(images, config, now);
        let approval = policy.current(admission, now);
        let input_before = openings_drained.then_some(input_before);
        self.scroll_step(images, now, input_before);
        self.settle_step(step, approval.clone(), input_before);
        self.observe(step, approval);
        self.rows.advance(self.receipt);
        self.retire_before = None;
        // An unknown refresh or unresolved selector is not a proof of irrelevance.
        if openings_drained && self.deferred_saves.is_empty() && self.saves.is_empty() && self.pending.is_empty()
            && self.scrolls.is_empty() && !self.public.iter().any(Public::unselected)
            && let (Some(n), Some(d)) = (mode.refresh_numerator, mode.refresh_denominator)
            && n != 0
        {
            let delay = config.calibrations().iter().map(|c| c.receipt_delay_p999_us.0).max().unwrap_or(0);
            let lookback = delay.saturating_add((1_000_000 * u64::from(d.get())).div_ceil(u64::from(n)));
            self.retire_before = input_before.and_then(|before| i64::try_from(lookback).ok()
                .and_then(|lookback| before.0.checked_sub(lookback)).map(SessionTimeUs));
        }
    }

    /// Take the confirmed saves received by `now`. An elevated save waits for
    /// its frame approval up to `ELEVATED_FRAME_WAIT_US`.
    fn drain_saves(&mut self, step: Step<'_>) {
        let now = step.now;
        let mut serviced = 0;
        for _ in 0..SAVE_QUEUE {
            let Some(save) = self.deferred_saves.pop_front() else { break };
            if save.confirmation.time().recv_t_us > now {
                self.deferred_saves.push_front(save);
                break;
            }
            let at = save.confirmation.time().recv_t_us;
            let approval = step.policy.for_receipt(save.proof, step.admission, save.visit, at, now);
            if approval.is_err() && now.0.saturating_sub(at.0) < ELEVATED_FRAME_WAIT_US {
                self.deferred_saves.push_front(save);
                break;
            }
            self.save_step(save, step, approval.ok().flatten());
            serviced += 1;
        }
        self.again |= serviced == SAVE_QUEUE && !self.deferred_saves.is_empty();
    }

    /// Take the openings and pointer rests received by `now`, while private
    /// slots remain. True when every command received by `now` was taken.
    fn drain_commands(&mut self, step: Step<'_>) -> bool {
        let now = step.now;
        let mut commands = std::mem::take(&mut self.deferred);
        let mut serviced = 0;
        while let Some(command) = commands.pop_front() {
            if serviced == 8 {
                self.again = true;
                self.deferred.push_back(command);
                self.deferred.extend(commands);
                return false;
            }
            if self.deferred.iter().any(|earlier| earlier.blocks(&command)) {
                self.deferred.push_back(command);
                continue;
            }
            if self.pending.len() == PRIVATE_SLOTS {
                self.deferred.push_back(command);
                self.deferred.extend(commands);
                return false;
            }
            let at = match &command {
                Command::Opening(opening) => opening.request.time.recv_t_us,
                Command::Rest(rest) => rest.at,
            };
            let (proof, visit) = match &command {
                Command::Opening(opening) => (opening.request.foreground_at_receipt, opening.visit),
                Command::Rest(rest) => (Some(rest.proof), rest.visit),
            };
            let approval = proof.map_or(Ok(None), |proof| step.policy.for_receipt(proof, step.admission, visit, at, now));
            if at > now || approval.is_err() && now.0.saturating_sub(at.0) < ELEVATED_FRAME_WAIT_US {
                self.deferred.push_back(command);
                continue;
            }
            let approval = approval.ok().flatten();
            serviced += 1;
            match command {
                Command::Opening(opening) => {
                    self.counters.opening_queue_max_us = self.counters.opening_queue_max_us.max(
                        u64::try_from(opening.dispatched.elapsed().as_micros()).unwrap_or(u64::MAX));
                    self.counters.receipt_to_handle_max_us = self.counters.receipt_to_handle_max_us.max(
                        now.0.saturating_sub(at.0).max(0) as u64);
                    #[cfg(feature = "dev-log")]
                    if let Some(delay) = opening.dispatched_session_us.and_then(|dispatch|
                        u64::try_from(dispatch - i128::from(at.0)).ok())
                    {
                        self.counters.receipt_to_dispatch_max_us = Some(self.counters.receipt_to_dispatch_max_us.unwrap_or(0).max(delay));
                    }
                    self.open_private(opening, step, approval);
                }
                Command::Rest(rest) => self.rest(rest, step, approval),
            }
        }
        // A producer can publish while selection is running. Receive its
        // bounded batch before using the input prefix for quiet/scroll work.
        let before = self.deferred.len();
        let saves_were_empty = self.deferred_saves.is_empty();
        self.receive_inputs();
        let commands_waiting = !self.input.is_empty();
        self.again |= self.deferred.len() > before || commands_waiting || saves_were_empty && !self.deferred_saves.is_empty();
        self.deferred.is_empty() && !commands_waiting
    }

    fn start_step(&mut self, images: &NativeImages, now: SessionTimeUs) {
        let Some(start) = &self.start else { return };
        let eligible = |frame: &FrameMetadata| frame.covered() && frame.admission == start.admission
            && frame.geometry.id == start.geometry && frame.source_t_us >= start.at;
        // An evicted eligible frame preceded every frame still in history, so
        // a later frame is never presented as the first one (ALG §8.2).
        let first = if images.last_evicted().is_some_and(|frame| frame.source_t_us >= start.at) {
            Some(Err(Missing::HistoryLost))
        } else {
            images.history().iter().find(|frame| eligible(&frame.metadata)).map(Ok)
        };
        if first.is_none() && now.0.saturating_sub(start.at.0) < SETTLED_US {
            return;
        }
        let Some(mut start) = self.start.take() else { return };
        let selected = self.retain(first.unwrap_or(Err(Missing::NoEligibleFrame)), still_png::Priority::Start);
        start.state = State::Selected(selected);
        self.push_public(start);
    }

    fn save_step(&mut self, command: Save, step: Step<'_>, approval: Option<FrameApproval>) {
        let save = command.confirmation;
        let at = save.time().recv_t_us;
        let admission = step.admission;
        let interval = approval.filter(|_| command.admission == admission && step.mode.geometry.id == command.geometry
            && save.monitor() == command.geometry.monitor)
            .map(|approval| Interval::approved(command.geometry, step.mode.capture_epoch, admission, &approval));
        let (trigger, role) = save_slot(save.kind());
        let state = match (save.kind(), interval) {
            (SaveKind::Checkpoint, Some(interval)) => {
                let image = still_time::latest(step.images, interval, at);
                State::Selected(self.retain(image.ok_or(Missing::NoEligibleFrame), still_png::Priority::Checkpoint))
            }
            (SaveKind::Final, Some(_)) => {
                self.quiet.invalidate(at);
                State::Settling
            }
            (_, None) => State::dropped(if command.admission != admission {
                DropReason::AdmissionClosed
            } else {
                DropReason::SaveIntervalChanged
            }),
        };
        self.push_public(Public { interval, save: Some(save), reservation: Some(command.reservation),
            ..Public::new(trigger, role, at, command.geometry, command.admission, state) });
    }

    fn rest(&mut self, rest: Rest, step: Step<'_>, approval: Option<FrameApproval>) {
        let admission = step.admission;
        let changed = if rest.admission != admission {
            Some(DropReason::AdmissionChanged)
        } else if rest.geometry != step.mode.geometry.id {
            Some(DropReason::GeometryChanged)
        } else {
            None
        };
        let (None, Some(approval)) = (changed, approval) else {
            let outcome = SlotOutcome::dropped(changed.unwrap_or(DropReason::FrameNotApproved));
            let slot = Public::new(Trigger::PointerRest, Role::Image, rest.at, rest.geometry, rest.admission,
                State::Done(outcome.clone()));
            rest.reservation.finish(slot.row(&outcome, &mut self.drop_log));
            return;
        };
        let interval = Interval::approved(rest.geometry, step.mode.capture_epoch, admission, &approval);
        let candidate = still_time::latest(step.images, interval, rest.at).ok_or(Missing::NoEligibleFrame);
        let selected = self.retain(candidate, still_png::Priority::Idle);
        self.push_public(Public { interval: Some(interval), pointer: rest.pointer, reservation: Some(rest.reservation),
            ..Public::new(Trigger::PointerRest, Role::Image, rest.at, rest.geometry, admission, State::Selected(selected)) });
    }

    pub fn changed(&mut self, frame: FrameMetadata) {
        let interval = Interval { geometry: frame.geometry.id, capture: frame.id.epoch,
            admission: frame.admission, approval: frame.approval_generation, elevated_visit: frame.elevated_visit() };
        self.observer.change = Some((interval, frame.source_t_us));
    }

    fn observe(&mut self, step: Step<'_>, approval: Option<FrameApproval>) {
        let now = step.now;
        let activity = SessionTimeUs(self.signals.last_activity.load(Ordering::Relaxed));
        if activity > self.observer.activity {
            self.observer.activity = activity;
            self.observer.at = SessionTimeUs(activity.0.saturating_add(OBSERVE_US));
        }
        if now < self.observer.at { return; }
        self.observer.at = SessionTimeUs(now.0.saturating_add(OBSERVE_US));
        let Some(approval) = approval else { return };
        let interval = step.interval(&approval);
        let Some(frame) = still_time::latest(step.images, interval, now) else { return };
        let changed = self.observer.change.is_some_and(|(scope, at)| scope == interval && now.0.saturating_sub(at.0) <= OBSERVE_US);
        if Some(frame.metadata.id) == self.observer.frame || !changed {
            return;
        }
        self.observer.frame = Some(frame.metadata.id);
        let selected = self.retain(Ok(frame), still_png::Priority::Idle);
        self.push_public(Public { interval: Some(interval),
            ..Public::new(Trigger::Observe, Role::Image, now, step.mode.geometry.id, step.admission, State::Selected(selected)) });
    }

    fn retain(&mut self, frame: Result<&NativeFrame, Missing>, priority: still_png::Priority) -> Selected {
        let frame = match frame { Ok(frame) => frame, Err(reason) => return Selected::Missing(reason) };
        match self.holds.retain(frame, priority) {
            Some(held) => Selected::Retained(held),
            None if !frame.native_pending() => Selected::Missing(Missing::HistoryLost),
            None => Selected::Capacity,
        }
    }

    /// The first frame after `end`, retained at the next priority, which may
    /// release lower-priority holds (ALG §4, IMG-7).
    fn select_next(&mut self, images: &NativeImages, interval: Interval, end: SessionTimeUs) -> Selected {
        match still_time::next(images, interval, end) {
            Ok(None) => Selected::Waiting,
            Ok(Some(frame)) => self.retain(Ok(frame), still_png::Priority::Next),
            Err(reason) => Selected::Missing(reason),
        }
    }

    fn push_public(&mut self, mut slot: Public) {
        let Some(reservation) = slot.reservation.take()
            .or_else(|| self.rows.reserve_public(self.receipt, slot.fallback(DropReason::StillOwnerClosed))) else { return };
        if self.public.len() >= PUBLIC_SLOTS {
            let lowest = self.public.iter().enumerate()
                .filter(|(_, old)| old.priority() < slot.priority()
                    && matches!(old.state, State::Settling | State::Selected(_)))
                .min_by_key(|(index, old)| (old.priority(), std::cmp::Reverse(*index)))
                .map(|(index, _)| index);
            if let Some(mut evicted) = lowest.and_then(|index| self.public.remove(index)) {
                let row = evicted.row(&SlotOutcome::dropped(DropReason::LowerPriority), &mut self.drop_log);
                if let Some(ticket) = evicted.reservation.take() {
                    ticket.finish(row);
                }
            } else {
                reservation.finish(slot.row(&SlotOutcome::dropped(DropReason::StillJobCapacity), &mut self.drop_log));
                return;
            }
        }
        slot.reservation = Some(reservation);
        self.public.push_back(slot);
    }

    pub fn advance_idle(&mut self, through: SessionTimeUs) {
        self.receipt = self.receipt.max(through);
        self.rows.advance(self.receipt);
    }

    /// End the unselected slots that `scope` selects with `slot_reason`, and
    /// every running scroll burst with `scroll_reason`; the quiet run restarts.
    fn abandon_unselected(&mut self, scope: impl Fn(&Public) -> bool, slot_reason: DropReason, scroll_reason: DropReason) {
        self.quiet.reset();
        for slot in &mut self.public {
            if scope(slot) {
                slot.state = State::dropped(slot_reason);
            }
        }
        for scroll in std::mem::take(&mut self.scrolls) {
            self.drop_scroll(&scroll, scroll_reason);
        }
    }

    pub fn geometry_changed(&mut self, geometry: GeometryId) {
        if let Some(mut start) = self.start.take() {
            start.state = State::dropped(DropReason::GeometryChangedBeforeStartFrame);
            self.push_public(start);
        }
        self.abandon_unselected(|slot| slot.geometry != geometry && slot.unselected(),
            DropReason::GeometryChangedBeforeSelection, DropReason::GeometryChangedBeforeScrollEnd);
        self.observer.reset();
    }

    pub fn finish_boundary(
        &mut self, prefix: AdmissionBoundary, cutoff: AdmissionBoundary,
        images: &NativeImages, mode: &MonitorCapture, stopping: bool, capture_available: bool,
    ) {
        let at_boundary = |stop, pause| DropReason::at_boundary(stopping, stop, pause);
        self.receipt = self.receipt.max(cutoff.time);
        if stopping {
            self.select_final(prefix, cutoff, images, mode, capture_available);
        }
        self.drop_queued_saves(at_boundary(DropReason::StopBeforeSaveSelection, DropReason::PauseBeforeSaveSelection));
        self.abandon_unselected(
            |slot| slot.unselected() || slot.settled_confirmed_t_us.is_some_and(|confirmed| confirmed >= cutoff.time),
            at_boundary(DropReason::StopBeforeSelection, DropReason::PauseBeforeSelection),
            at_boundary(DropReason::StopBeforeScrollEnd, DropReason::PauseBeforeScrollEnd),
        );
        if let Some(mut start) = self.start.take() {
            start.state = State::dropped(at_boundary(DropReason::StopBeforeStartFrame, DropReason::PauseBeforeStartFrame));
            self.push_public(start);
        }
        self.observer.reset();
        self.observer.at = SessionTimeUs(cutoff.time.0.saturating_add(OBSERVE_US));
    }

    /// The final still at Stop: the latest covered frame of the capture epoch
    /// before the admitted prefix.
    fn select_final(&mut self, prefix: AdmissionBoundary, cutoff: AdmissionBoundary, images: &NativeImages,
        mode: &MonitorCapture, capture_available: bool,
    ) {
        let latest = capture_available.then(|| images.history().iter().rev().find(|frame| {
            frame.metadata.covered()
                && frame.metadata.geometry.id == mode.geometry.id && frame.metadata.id.epoch == mode.capture_epoch
                && frame.metadata.admission == prefix.epoch && frame.metadata.source_t_us < prefix.time
                && frame.metadata.recv_t_us < prefix.time
        })).flatten();
        let state = latest.map_or_else(
            || State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch),
            |frame| State::Selected(self.retain(Ok(frame), still_png::Priority::Final)),
        );
        self.push_public(Public::new(Trigger::Final, Role::Image, cutoff.time, mode.geometry.id, prefix.epoch, state));
    }

    /// End every queued confirmed save with `reason`.
    fn drop_queued_saves(&mut self, reason: DropReason) {
        self.receive_inputs();
        while let Some(command) = self.deferred_saves.pop_front().or_else(|| self.saves.try_recv().ok()) {
            let save = command.confirmation;
            let (trigger, role) = save_slot(save.kind());
            let at = save.time().recv_t_us;
            self.push_public(Public { save: Some(save), reservation: Some(command.reservation),
                ..Public::new(trigger, role, at, command.geometry, command.admission, State::dropped(reason)) });
        }
    }

    pub fn finish_private_prefix(
        &mut self, cutoff: AdmissionBoundary, images: &NativeImages,
        config: &ResolvedCaptureConfig, terminal: bool,
    ) {
        self.receive_inputs();
        // Deliver only already approved requests with a reserved input
        // reference. At a boundary we never advance a new quiet window.
        self.take_decided(|_| !terminal, |stills, entry, permission| {
            if permission.at <= cutoff.time {
                stills.publish_private(entry, permission, images, config);
            }
        });
        if terminal {
            self.deferred.clear();
            for _ in 0..CHANNEL { if self.input.try_recv().is_err() { break; } }
        }
        self.abandon_unselected(Public::unselected,
            DropReason::AdmissionClosedBeforeSelection, DropReason::AdmissionClosedBeforeScrollEnd);
    }

    pub fn advance_boundary(&self, at: SessionTimeUs) {
        self.rows.advance(SessionTimeUs(at.0.saturating_add(1)));
    }

    /// Finish old selected work before replacing its native and CPU pools.
    pub fn prepare_epoch_end(&mut self, images: &NativeImages, config: &ResolvedCaptureConfig, now: SessionTimeUs) {
        self.resolve_private(images, config, now);
        self.abandon_unselected(Public::unselected,
            DropReason::GeometryChangedBeforeSelection, DropReason::GeometryChangedBeforeScrollEnd);
    }

    pub fn flush_diagnostics(&mut self) {
        self.diagnostics.flush();
        crate::devlog::devlog!("stills", "commands={:?} saves={:?} owner_rejected_commands={} owner_rejected_saves={}",
            self.input.counts(), self.saves.counts(), self.rejected_commands, self.rejected_saves);
    }
    #[cfg(feature = "dev-log")]
    pub fn retired_owner_wait(&mut self, used: usize) {
        self.diagnostics.note(diagnostics::Event::RetiredOwnerWait, Some(used));
    }

    pub fn epoch_drained(&self) -> bool { self.drained() && self.pending.is_empty() }

    pub fn drained(&self) -> bool {
        self.public.is_empty()
    }
}


#[cfg(test)]
mod scheduling_tests {
    use super::*;
    use crate::{capture::{input::WheelAxis, observation::ProvisionalInputKind}, protocol::{
        DeviceId, Evidence, ObservationId, RecordTime, SourceSequence, UnavailableReason, ipc::Producer,
    }};

    pub(super) fn opening(kind: ProvisionalInputKind, device: u64, at: i64) -> Command {
        let (_, decision) = sync_channel(1);
        Command::Opening(Opening { request: ProvisionalInputObservation {
            id: ObservationId(at as u64), admission: AdmissionEpoch(1),
            time: RecordTime { recv_t_us: SessionTimeUs(at), source_t_us: None, source_uncertainty_us: None, coarse: None },
            kind, geometry: Evidence::Unavailable(UnavailableReason::NotObserved),
            position: Evidence::Unavailable(UnavailableReason::NotObserved), device: Some(DeviceId(device)),
            foreground_at_receipt: None, producer: Producer::RawInput, source_sequence: SourceSequence(1), packet_part: 0,
        }, visit: None, decision, dispatched: std::time::Instant::now(),
            #[cfg(feature = "dev-log")] dispatched_session_us: None,
        })
    }

    #[test]
    fn future_commands_drain_into_the_old_budget_and_preserve_both_overflow_rules() {
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (requests, mut stills) = Stills::new(rows.remove(0), Arc::default());
        let push = |id| {
            assert!(requests.post(&requests.send, opening(ProvisionalInputKind::PreAction, 1, id)));
        };
        for id in 0..12 { push(id); }
        stills.receive_inputs();
        assert_eq!(requests.send.counts().evicted, 2);
        for id in 12..=66 { push(id); stills.receive_inputs(); }
        assert!(stills.input.is_empty());
        assert_eq!(stills.rejected_commands, 1);
        let ids = stills.deferred.iter().map(|command| {
            let Command::Opening(item) = command else { panic!("expected opening") };
            item.request.time.recv_t_us.0
        }).collect::<Vec<_>>();
        assert_eq!(ids, (2..66).collect::<Vec<_>>());
    }

    #[test]
    fn deferred_scroll_tick_fences_its_stream_but_not_independent_requests() {
        use ProvisionalInputKind::{Scroll, PreAction};
        let old = opening(Scroll { axis: WheelAxis::Vertical }, 1, 100);
        let newer = opening(Scroll { axis: WheelAxis::Vertical }, 1, 200);
        assert!(old.blocks(&newer));
        assert!(!old.blocks(&opening(Scroll { axis: WheelAxis::Vertical }, 2, 200)));
        assert!(!old.blocks(&opening(Scroll { axis: WheelAxis::Horizontal }, 1, 200)));
        assert!(!old.blocks(&opening(PreAction, 1, 200)));
    }
}

#[cfg(test)]
impl Stills {
    pub(super) fn fixture_select(&mut self, images: &super::native::NativeImages, metadata: &FrameMetadata) {
        assert!(self.fixture_try_select(images, metadata));
    }
    pub(super) fn fixture_try_select(&mut self, images: &super::native::NativeImages, metadata: &FrameMetadata) -> bool {
        let interval = super::still_time::Interval { geometry: metadata.geometry.id, capture: metadata.id.epoch,
            admission: metadata.admission, approval: metadata.approval_generation, elevated_visit: metadata.elevated_visit() };
        let at = SessionTimeUs(metadata.source_t_us.0 - 1);
        let selected = self.select_next(images, interval, at);
        let retained = matches!(selected, slot::Selected::Retained(_));
        let mut slot = slot::Public::new(slot::Trigger::Next, slot::Role::Image, at,
            metadata.geometry.id, metadata.admission, slot::State::Selected(selected));
        slot.interval = Some(interval);
        self.public.push_back(slot);
        retained
    }
}

#[cfg(test)]
impl Stills {
    pub(super) fn fixture_drain_hook(&mut self, hook: Box<dyn FnMut(Instant, Instant)>) { self.fixture_drain_wait = Some(hook); }
    pub(super) fn fixture_before_drain_wait(&mut self, input: Instant, progress: Instant) {
        if let Some(hook) = &mut self.fixture_drain_wait { hook(input, progress); }
    }
}
