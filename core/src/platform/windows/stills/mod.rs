//! The CPU download owner selects Before/Seen. Capture retains native work for in-flight copies.
//!
//! - `slot`: public slots and the still rows they write;
//! - `private`: journal reservations and selection for classified input;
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

use std::time::Instant;

use std::{
    collections::VecDeque,
    sync::{Arc, atomic::{AtomicI64, Ordering}},
};

use crate::{
    capture::{frame::FrameMetadata, observation::ProvisionalInputObservation, save::{SaveKind, SaveObservation}},
    config::ResolvedCaptureConfig,
    package::metadata::MonitorCapture,
    protocol::{AdmissionEpoch, FrameId, GeometryId, SessionTimeUs, ipc::{ForegroundAtReceipt, elevated::VisitBinding}},
    session::AdmissionBoundary,
};

use super::{
    context::{MediaSnapshot, PointerLink},
    native::{FrameHistory, Holds, NativeFrame},
    pipeline::{Wake, channel}, readback, still_png, still_rows,
    still_time::{self, Interval, Missing},
};

pub(super) use work::FrameWork;

pub(super) use private::{EarlyRows, trigger_rows};
pub(super) use slot::{DropReason, Role, StillRow, Trigger, fallback_row, save_slot};
#[cfg(test)]
pub(super) use slot::tests::saved_row;

use private::Opening;
use scroll::{MAX_SCROLLS, Scroll};
pub(super) use settle::{QuietStep, quiet_step};
use settle::Quiet;
use slot::{DropLog, Public, Selected, SlotOutcome, State};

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
    fn received(&self) -> SessionTimeUs {
        match self {
            Self::Opening(opening) => opening.request.time.recv_t_us,
            Self::Rest(rest) => rest.at,
        }
    }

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

    pub fn recognized(&self, request: ProvisionalInputObservation, visit: Option<VisitBinding>, rows: EarlyRows,
        scroll_links: [Option<std::sync::mpsc::Receiver<crate::protocol::EventRef>>; 2]) {
        self.post(&self.send, Command::Opening(Opening { request, visit, rows, scroll_links, dispatched: Instant::now(),
            #[cfg(feature = "dev-log")]
            dispatched_session_us: super::clock::qpc().ok().and_then(crate::devlog::session_us),
        }));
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
    history: &'a FrameHistory,
    mode: &'a MonitorCapture,
    policy: &'a MediaSnapshot,
    config: &'a ResolvedCaptureConfig,
    admission: AdmissionEpoch,
    now: SessionTimeUs,
}

impl Step<'_> {
    fn receipt_interval(&self, proof: ForegroundAtReceipt, visit: Option<VisitBinding>, at: SessionTimeUs) -> Option<Interval> {
        self.policy.still_interval(self.mode.geometry.id, self.mode.capture_epoch, self.admission, at, Some((proof, visit)))
    }
}

pub(super) struct Stills {
    pub(super) progress: std::rc::Rc<std::cell::RefCell<(Instant, Option<channel::Receiver<Instant>>)>>,
    selected_since: Option<Instant>,
    pub(super) drain_reports: Option<super::readback::DrainSender>,
    pub(super) watch: Option<channel::Sender<Option<Instant>>>,
    watch_state: Option<Instant>,
    pub(super) selection: Option<(super::readback_selection::Input, super::pipeline::Notify)>,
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
         Self { progress: std::rc::Rc::new(std::cell::RefCell::new((Instant::now(), None))), selected_since: None, watch: None, drain_reports: None, watch_state: None, selection: None, #[cfg(test)] fixture_drain_wait: None, again: false, input, rows, receipt: SessionTimeUs(0), saves, deferred: VecDeque::new(), deferred_saves: VecDeque::new(), rejected_commands: 0, rejected_saves: 0, signals,
             seen_action: SessionTimeUs(0), observer, scrolls: Vec::with_capacity(MAX_SCROLLS), holds: Holds::new(budget),
             public: VecDeque::with_capacity(PUBLIC_SLOTS), start: None,
             quiet: Quiet::default(), drop_log: DropLog::default(), diagnostics: Default::default(), counters: Default::default(), retire_before: None })
    }

    pub fn receive_inputs(&mut self) {
        self.rejected_commands = self.rejected_commands.saturating_add(receive_pending(&mut self.input, &mut self.deferred, CHANNEL));
        self.rejected_saves = self.rejected_saves.saturating_add(receive_pending(&mut self.saves, &mut self.deferred_saves, SAVE_QUEUE + 1));
    }

    pub fn arm_start(&mut self, boundary: AdmissionBoundary, geometry: GeometryId) {
        let mut start = Public::new(Trigger::Start, Role::Image, boundary.time, geometry, boundary.epoch,
            State::Selected(Selected::Waiting));
        start.reservation = self.rows.reserve_public(boundary.time, start.fallback(DropReason::StartFrameUnavailable), None);
        if start.reservation.is_some() {
            self.start = Some(start);
        }
    }

    pub fn step(
        &mut self, history: &FrameHistory, mode: &MonitorCapture, policy: &MediaSnapshot,
        config: &ResolvedCaptureConfig, admission: AdmissionEpoch, now: SessionTimeUs,
    ) {
        self.again = false;
        let step = Step { history, mode, policy, config, admission, now };
        let input_before = SessionTimeUs(self.signals.input_before.load(Ordering::Acquire));
        self.receive_inputs();
        self.receipt = self.receipt.max(now);
        let action = SessionTimeUs(self.signals.last_action.load(Ordering::Acquire));
        if action > self.seen_action && action <= now {
            self.seen_action = action;
            self.quiet.invalidate(action);
        }
        self.start_step(history, self.receipt);
        self.drain_saves(step);
        let openings_drained = self.drain_commands(step);
        let interval = policy.still_interval(mode.geometry.id, mode.capture_epoch, admission, now, None);
        let input_before = openings_drained.then_some(input_before);
        self.scroll_step(history, now, input_before);
        self.settle_step(step, interval, input_before);
        self.observe(step, interval);
        self.rows.advance(self.receipt);
        self.retire_before = None;
        // An unknown refresh or unresolved selector is not a proof of irrelevance.
        if openings_drained && self.deferred_saves.is_empty() && self.saves.is_empty()
            && self.start.is_none() && self.scrolls.is_empty() && !self.public.iter().any(Public::unselected)
            && let (Some(n), Some(d)) = (mode.refresh_numerator, mode.refresh_denominator)
            && n != 0
        {
            let delay = config.calibrations().iter().map(|c| c.receipt_delay_p999_us.0).max().unwrap_or(0);
            let lookback = delay.saturating_add((1_000_000 * u64::from(d.get())).div_ceil(u64::from(n)));
            self.retire_before = input_before.and_then(|before| i64::try_from(lookback).ok()
                .and_then(|lookback| before.0.checked_sub(lookback)).map(SessionTimeUs));
        }
    }

    /// Process due save notifications in arrival order.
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
            let interval = step.receipt_interval(save.proof, save.visit, at);
            self.save_step(save, step, interval);
            serviced += 1;
        }
        self.again |= serviced == SAVE_QUEUE && !self.deferred_saves.is_empty();
    }

    /// Take recognized actions and pointer rests received by `now`. True when every command received by `now` was taken.
    fn drain_commands(&mut self, step: Step<'_>) -> bool {
        let now = step.now;
        let mut commands = std::mem::take(&mut self.deferred);
        while let Some(command) = commands.pop_front() {
            if self.deferred.iter().any(|earlier| earlier.blocks(&command)) {
                self.deferred.push_back(command);
                continue;
            }
            let at = command.received();
            let (proof, visit) = match &command {
                Command::Opening(opening) => (opening.request.foreground_at_receipt, opening.visit),
                Command::Rest(rest) => (Some(rest.proof), rest.visit),
            };
            if at > now {
                self.deferred.push_back(command);
                continue;
            }
            let interval = proof.and_then(|proof| step.receipt_interval(proof, visit, at));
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
                    self.select_action(opening, step, interval);
                }
                Command::Rest(rest) => self.rest(rest, step, interval),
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

    fn start_step(&mut self, history: &FrameHistory, now: SessionTimeUs) {
        let Some(start) = self.start.as_mut() else { return };
        if let Some((input, notify)) = &self.selection {
            let State::Selected(selection) = &mut start.state else { return };
            self.holds.resolve_buffer(selection, history);
            if matches!(selection, Selected::Buffer(..)) { return; }
            if matches!(selection, Selected::Waiting | Selected::AwaitNext(_)) {
                if history.last_evicted.as_ref().is_some_and(|frame| frame.source_t_us >= start.at) {
                    *selection = Selected::Missing(Missing::HistoryLost);
                } else if (matches!(selection, Selected::Waiting) || now.0.saturating_sub(start.at.0) < SETTLED_US)
                    && selection.needs_next(history) && let Some(tail) = history.records.back() {
                    let scope = Interval { geometry: start.geometry, capture: tail.metadata.id.epoch,
                        admission: start.admission, elevated_visit: None };
                    let ticket = super::readback_selection::single(input, notify.clone(), history, scope,
                        super::readback_selection::Query::Start(start.at));
                    *selection = Selected::Buffer(ticket, still_png::Priority::Start);
                    return;
                } else if now.0.saturating_sub(start.at.0) < SETTLED_US {
                    return;
                } else {
                    *selection = Selected::Missing(Missing::NoEligibleFrame);
                }
            }
            if let Some(start) = self.start.take() { self.push_public(start); }
            return;
        }
        let eligible = |frame: &FrameMetadata| frame.covered() && frame.admission == start.admission
            && frame.geometry.id == start.geometry && frame.source_t_us >= start.at;
        // An evicted eligible frame preceded every frame still in history, so
        // a later frame is never presented as the first one (ALG §8.2).
        let first = if history.last_evicted.as_ref().is_some_and(|frame| frame.source_t_us >= start.at) {
            Some(Err(Missing::HistoryLost))
        } else {
            history.first_matching(eligible).map(Ok)
        };
        if first.is_none() && now.0.saturating_sub(start.at.0) < SETTLED_US {
            return;
        }
        let Some(mut start) = self.start.take() else { return };
        let selected = self.retain(first.unwrap_or(Err(Missing::NoEligibleFrame)), still_png::Priority::Start);
        start.state = State::Selected(selected);
        self.push_public(start);
    }

    fn save_step(&mut self, command: Save, step: Step<'_>, interval: Option<Interval>) {
        let save = command.confirmation;
        let at = save.time().recv_t_us;
        let admission = step.admission;
        let interval = interval.filter(|_| command.admission == admission && step.mode.geometry.id == command.geometry
            && save.monitor() == command.geometry.monitor);
        let (trigger, role) = save_slot(save.kind());
        let state = match (save.kind(), interval) {
            (SaveKind::Checkpoint, Some(interval)) => {
                State::Selected(self.choose_latest(step.history, interval, at, still_png::Priority::Checkpoint))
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

    fn rest(&mut self, rest: Rest, step: Step<'_>, interval: Option<Interval>) {
        let admission = step.admission;
        let changed = if rest.admission != admission {
            Some(DropReason::AdmissionChanged)
        } else if rest.geometry != step.mode.geometry.id {
            Some(DropReason::GeometryChanged)
        } else {
            None
        };
        let (None, Some(interval)) = (changed, interval) else {
            let outcome = SlotOutcome::dropped(changed.unwrap_or(DropReason::FrameNotApproved));
            let slot = Public::new(Trigger::PointerRest, Role::Image, rest.at, rest.geometry, rest.admission,
                State::Done(outcome.clone()));
            rest.reservation.finish(slot.row(&outcome, &mut self.drop_log));
            return;
        };
        let selected = self.choose_latest(step.history, interval, rest.at, still_png::Priority::Idle);
        self.push_public(Public { interval: Some(interval), pointer: rest.pointer, reservation: Some(rest.reservation),
            ..Public::new(Trigger::PointerRest, Role::Image, rest.at, rest.geometry, admission, State::Selected(selected)) });
    }

    pub fn changed(&mut self, frame: FrameMetadata) {
        let interval = Interval { geometry: frame.geometry.id, capture: frame.id.epoch,
            admission: frame.admission, elevated_visit: frame.elevated_visit() };
        self.observer.change = Some((interval, frame.source_t_us));
    }

    fn observe(&mut self, step: Step<'_>, interval: Option<Interval>) {
        let now = step.now;
        let activity = SessionTimeUs(self.signals.last_activity.load(Ordering::Relaxed));
        if activity > self.observer.activity {
            self.observer.activity = activity;
            self.observer.at = SessionTimeUs(activity.0.saturating_add(OBSERVE_US));
        }
        if now < self.observer.at { return; }
        self.observer.at = SessionTimeUs(now.0.saturating_add(OBSERVE_US));
        let Some(interval) = interval else { return };
        let changed = self.observer.change.is_some_and(|(scope, at)| scope == interval && now.0.saturating_sub(at.0) <= OBSERVE_US);
        if !changed { return; }
        let selected = if let Some((input, notify)) = &self.selection {
            let ticket = super::readback_selection::single(input, notify.clone(), step.history, interval,
                super::readback_selection::Query::Observe(now));
            Selected::Buffer(ticket, still_png::Priority::Idle)
        } else {
            let Some(frame) = still_time::latest(step.history, interval, now) else { return };
            if Some(frame.metadata.id) == self.observer.frame { return; }
            self.observer.frame = Some(frame.metadata.id);
            self.retain(Ok(frame), still_png::Priority::Idle)
        };
        self.push_public(Public { interval: Some(interval),
            ..Public::new(Trigger::Observe, Role::Image, now, step.mode.geometry.id, step.admission, State::Selected(selected)) });
    }

    fn choose_latest(&mut self, history: &FrameHistory, interval: Interval, cutoff: SessionTimeUs,
        priority: still_png::Priority) -> Selected {
        if let Some((input, notify)) = &self.selection {
            let ticket = super::readback_selection::single(input, notify.clone(), history, interval, super::readback_selection::Query::Latest(cutoff));
            return Selected::Buffer(ticket, priority);
        }
        let candidate = still_time::latest(history, interval, cutoff).ok_or(Missing::NoEligibleFrame);
        self.retain(candidate, priority)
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
    fn select_next(&mut self, history: &FrameHistory, interval: Interval, end: SessionTimeUs) -> Selected {
        if let Some((input, notify)) = &self.selection {
            if history.last_evicted.as_ref().is_some_and(|frame| frame.source_t_us > end) {
                return Selected::Missing(Missing::HistoryLost);
            }
            let tail = history.records.back();
            if tail.is_none_or(|f| f.metadata.source_t_us <= end) {
                return Selected::AwaitNext(tail.map(|f| f.metadata.id));
            }
            let ticket = super::readback_selection::single(input, notify.clone(), history, interval,
                super::readback_selection::Query::Next(end));
            return Selected::Buffer(ticket, still_png::Priority::Next);
        }
        match still_time::next(history, interval, end) {
            Ok(None) => Selected::Waiting,
            Ok(Some(frame)) => self.retain(Ok(frame), still_png::Priority::Next),
            Err(reason) => Selected::Missing(reason),
        }
    }

    fn push_public(&mut self, mut slot: Public) {
        let Some(reservation) = slot.reservation.take()
            .or_else(|| self.rows.reserve_public(self.receipt, slot.fallback(DropReason::StillOwnerClosed), slot.link.take())) else { return };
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

    fn close_settled(&mut self, prefix: AdmissionBoundary, reason: DropReason) {
        for slot in &mut self.public {
            if slot.settled_confirmed_t_us.is_some_and(|confirmed| confirmed >= prefix.time) {
                slot.state = State::dropped(reason);
            }
        }
    }

    fn close_selection(&mut self, prefix: AdmissionBoundary, reason: DropReason) {
        // Scrolls still need the last input ticks before their end is known.
        self.quiet.reset();
        for slot in &mut self.public {
            if matches!(slot.state, State::Selected(Selected::Buffer(..)))
                || matches!((&slot.trigger, &slot.state), (Trigger::Next, State::Selected(Selected::Retained(_)))) {
                // Preserve the first closure reason across repeated prefix-drain passes.
                slot.closed_selection.get_or_insert((prefix, reason));
            } else if slot.closed_selection.is_none() && slot.unselected() {
                slot.state = State::dropped(reason);
            }
        }
    }

    /// Consume already delivered choices while their original history is still available.
    /// No new request may select a replacement from the next geometry.
    fn finish_geometry_selections(&mut self, history: &FrameHistory, current: Option<GeometryId>) {
        self.quiet.reset();
        for slot in &mut self.public {
            if current == Some(slot.geometry) { continue; }
            if let State::Selected(choice) = &mut slot.state {
                self.holds.resolve_buffer(choice, history);
            }
            if slot.unselected() {
                slot.state = State::dropped(DropReason::GeometryChangedBeforeSelection);
            }
        }
        if let Some(mut start) = self.start.take_if(|slot| current.is_some()
            || matches!(slot.state, State::Selected(Selected::Buffer(..)))) {
            if let State::Selected(choice) = &mut start.state {
                self.holds.resolve_buffer(choice, history);
            }
            if start.unselected() {
                start.state = State::dropped(DropReason::GeometryChangedBeforeStartFrame);
            }
            self.push_public(start);
        }
        for scroll in std::mem::take(&mut self.scrolls) {
            self.drop_scroll(scroll, DropReason::GeometryChangedBeforeScrollEnd);
        }
    }

    pub fn geometry_changed(&mut self, geometry: GeometryId, history: &FrameHistory) {
        self.finish_geometry_selections(history, Some(geometry));
        self.observer.reset();
    }

    pub fn finish_boundary(
        &mut self, prefix: AdmissionBoundary, cutoff: AdmissionBoundary,
        history: &FrameHistory, mode: &MonitorCapture, stopping: bool, capture_available: bool,
    ) {
        let at_boundary = |stop, pause| DropReason::at_boundary(stopping, stop, pause);
        self.receipt = self.receipt.max(cutoff.time);
        if stopping {
            self.select_final(prefix, cutoff, history, mode, capture_available);
        }
        self.drop_queued_saves(at_boundary(DropReason::StopBeforeSaveSelection, DropReason::PauseBeforeSaveSelection));
        self.close_settled(prefix, at_boundary(DropReason::StopBeforeSelection, DropReason::PauseBeforeSelection));
        self.close_selection(prefix,
            at_boundary(DropReason::StopBeforeSelection, DropReason::PauseBeforeSelection),
        );
        if let Some(mut start) = self.start.take() {
            let reason = at_boundary(DropReason::StopBeforeStartFrame, DropReason::PauseBeforeStartFrame);
            if matches!(start.state, State::Selected(Selected::Buffer(..))) {
                start.closed_selection = Some((prefix, reason));
            } else {
                start.state = State::dropped(reason);
            }
            self.push_public(start);
        }
        self.observer.reset();
        self.observer.at = SessionTimeUs(cutoff.time.0.saturating_add(OBSERVE_US));
    }

    /// The final still at Stop: the latest covered frame of the capture epoch
    /// before the admitted prefix.
    fn select_final(&mut self, prefix: AdmissionBoundary, cutoff: AdmissionBoundary, history: &FrameHistory,
        mode: &MonitorCapture, capture_available: bool,
    ) {
        let scope = Interval { geometry: mode.geometry.id, capture: mode.capture_epoch, admission: prefix.epoch, elevated_visit: None };
        let state = if !capture_available {
            State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch)
        } else if let Some((input, notify)) = &self.selection {
            let ticket = super::readback_selection::single(input, notify.clone(), history, scope,
                super::readback_selection::Query::Final(prefix.time));
            State::Selected(Selected::Buffer(ticket, still_png::Priority::Final))
        } else {
            history.last_matching(|frame| super::readback_selection::final_frame(frame, scope, prefix.time))
                .map_or_else(|| State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch),
                    |frame| State::Selected(self.retain(Ok(frame), still_png::Priority::Final)))
        };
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

    pub fn finish_input_prefix(&mut self, cutoff: AdmissionBoundary, history: &FrameHistory, mode: &MonitorCapture,
        policy: &MediaSnapshot, config: &ResolvedCaptureConfig, certified: bool, expired: bool, stopping: bool) {
        self.receive_inputs();
        let step = Step { history, mode, policy, config, admission: cutoff.epoch, now: cutoff.time };
        self.deferred.retain(|command| command.received() < cutoff.time);
        if certified || expired {
            // The input prefix is closed. Process its last batch before closing selection.
            while let Some(command) = self.deferred.pop_front() {
                match command {
                    Command::Opening(opening) => {
                        let at = opening.request.time.recv_t_us;
                        let interval = opening.request.foreground_at_receipt.and_then(|proof| step.receipt_interval(proof, opening.visit, at));
                        self.select_action(opening, step, interval);
                    }
                    Command::Rest(rest) => {
                        let interval = step.receipt_interval(rest.proof, rest.visit, rest.at);
                        self.rest(rest, step, interval);
                    }
                }
            }
            if certified {
                self.finish_scroll_prefix(history, cutoff.time, stopping);
            } else {
                for scroll in std::mem::take(&mut self.scrolls) {
                    self.drop_scroll(scroll, DropReason::AdmissionClosedBeforeScrollEnd);
                }
            }
        } else {
            self.drain_commands(step);
        }
        self.close_selection(cutoff, DropReason::AdmissionClosedBeforeSelection);
    }

    pub fn advance_boundary(&self, at: SessionTimeUs) {
        self.rows.advance(SessionTimeUs(at.0.saturating_add(1)));
    }

    /// Finish old selected work before replacing its native and CPU pools.
    pub fn prepare_epoch_end(&mut self, history: &FrameHistory) {
        self.finish_geometry_selections(history, None);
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
        let (_, mut lanes, _worker) = still_png::Worker::new(1);
        let rows = EarlyRows::reserve(&lanes.remove(0), SessionTimeUs(at), kind);
        Command::Opening(Opening { request: ProvisionalInputObservation {
            id: ObservationId(at as u64), admission: AdmissionEpoch(1),
            time: RecordTime { recv_t_us: SessionTimeUs(at), source_t_us: None, source_uncertainty_us: None, coarse: None },
            kind, geometry: Evidence::Unavailable(UnavailableReason::NotObserved),
            position: Evidence::Unavailable(UnavailableReason::NotObserved), device: Some(DeviceId(device)),
            foreground_at_receipt: None, producer: Producer::RawInput, source_sequence: SourceSequence(1), packet_part: 0,
        }, visit: None, rows, scroll_links: [None, None], dispatched: std::time::Instant::now(),
            #[cfg(feature = "dev-log")] dispatched_session_us: None,
        })
    }

    #[test]
    fn geometry_retirement_consumes_ready_pixels_without_waiting_for_other_tickets() {
        use super::super::readback_selection::{Candidate, Choice};
        use crate::protocol::{GeometryEpoch, QpcTick};
        use std::sync::mpsc::sync_channel;
        let history = FrameHistory {
            records: VecDeque::new(), last_evicted: None, change_revision: 0,
            #[cfg(feature = "dev-log")] metadata_compactions: 0,
        };
        for replace_pool in [false, true] {
            let (_, mut rows, _worker) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Arc::default());
            let pixels = Arc::new(readback::fixture_pixels(1));
            let meta = &pixels.metadata;
            let ready = |priority| {
                let (send, receive) = sync_channel(1);
                let candidate = Candidate { id: meta.id, pixels: Some(pixels.clone()) };
                assert!(send.try_send(Ok(Choice::Frame(candidate))).is_ok());
                State::Selected(Selected::Buffer(receive, priority))
            };
            let at = SessionTimeUs(1);
            stills.arm_start(AdmissionBoundary { epoch: meta.admission, qpc: QpcTick(1), time: at }, meta.geometry.id);
            stills.start.as_mut().unwrap().state = ready(still_png::Priority::Start);
            let (pending, ticket) = sync_channel(1);
            for state in [ready(still_png::Priority::Next), State::Selected(Selected::Buffer(ticket, still_png::Priority::Next))] {
                stills.public.push_back(Public::new(Trigger::Next, Role::Image, at, meta.geometry.id, meta.admission, state));
            }
            if replace_pool {
                stills.prepare_epoch_end(&history);
            } else {
                stills.geometry_changed(GeometryId { epoch: GeometryEpoch(2), ..meta.geometry.id }, &history);
            }
            assert!(stills.start.is_none());
            assert!(matches!(stills.public[1].state,
                State::Done(SlotOutcome::Dropped { reason: DropReason::GeometryChangedBeforeSelection })));
            assert!(pending.try_send(Err(Missing::HistoryLost)).is_err());
            let State::Selected(Selected::Retained(next)) = &stills.public[0].state else { panic!() };
            let State::Selected(Selected::Retained(start)) = &stills.public[2].state else { panic!() };
            assert_eq!(next.metadata.id, meta.id);
            assert!(std::rc::Rc::ptr_eq(next, start));
        }
    }

    #[test]
    fn closing_selection_checks_settled_confirmation_against_admission() {
        use crate::protocol::{GeometryEpoch, MonitorId, QpcTick};
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Arc::default());
        let geometry = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) };
        let prefix = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(100), time: SessionTimeUs(100) };
        for confirmed in [99, 100, 101] {
            let state = State::Done(SlotOutcome::Saved { image: None, deduplicated: false, capture_revision: None });
            let mut slot = Public::new(Trigger::Settled, Role::Image, SessionTimeUs(80), geometry, prefix.epoch, state);
            slot.settled_confirmed_t_us = Some(SessionTimeUs(confirmed));
            stills.public.push_back(slot);
        }
        stills.close_settled(prefix, DropReason::StopBeforeSelection);
        let mut slots = stills.public.iter();
        assert!(matches!(slots.next().unwrap().state, State::Done(SlotOutcome::Saved { .. })));
        assert!(slots.all(|slot| matches!(slot.state, State::Done(SlotOutcome::Dropped { reason: DropReason::StopBeforeSelection }))));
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

        // The surviving queue is already bounded. Process every due action,
        // including the ninth, while leaving future receipts in order.
        let worker = super::super::controller::WorkerSession::still_fixture(std::env::temp_dir());
        let pixels = readback::fixture_pixels(1);
        let mode = MonitorCapture {
            device_path: "still-command-fixture".into(), geometry: pixels.metadata.geometry,
            capture_epoch: pixels.metadata.id.epoch, refresh_numerator: None, refresh_denominator: None,
            rotation: 0, primary: true, hdr: false, sdr_white_level: None, conversion: pixels.metadata.color,
            tone_map: None, fp16_fallback_hresult: None, border_visible: true, cursor_in_pixels: false,
            video_connected: true, counters: Default::default(), unavailable: Default::default(),
        };
        let history = FrameHistory {
            records: VecDeque::new(), last_evicted: None, change_revision: 0,
            #[cfg(feature = "dev-log")] metadata_compactions: 0,
        };
        let mut policy = super::super::context::FramePolicy::default().connect_media(Default::default());
        let step = Step { history: &history, mode: &mode, policy: policy.latest(), config: worker.config(),
            admission: AdmissionEpoch(1), now: SessionTimeUs(63) };
        assert!(!stills.drain_commands(step));
        assert_eq!(stills.deferred.iter().map(|command| command.received().0).collect::<Vec<_>>(), [64, 65]);
        assert!(stills.drain_commands(Step { now: SessionTimeUs(65), ..step }));
        assert!(stills.deferred.is_empty());
        assert_eq!(stills.counters.receipt_to_handle_max_us, 61);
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
            admission: metadata.admission, elevated_visit: metadata.elevated_visit() };
        let at = SessionTimeUs(metadata.source_t_us.0 - 1);
        let selected = self.select_next(&images.history, interval, at);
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
