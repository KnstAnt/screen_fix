//! The CPU owner selects every still and shares one physical job across its uses.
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

#[cfg(any(test, feature = "dev-log"))]
use std::time::Instant;

use std::{
    collections::VecDeque,
    sync::Arc,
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
    native::{FrameHistory, NativeFrame},
    pipeline::{Wake, channel}, readback, still_png, still_rows,
    still_time::{self, Interval, Missing},
};

pub(super) use work::FrameWork;

pub(super) use private::{EarlyRows, trigger_rows};
pub(super) use slot::{DropReason, Role, StillRow, Trigger, save_slot};
#[cfg(test)]
pub(super) use slot::tests::{elevated_row, elevated_row_at, saved_row};

use private::Opening;
pub(super) use scroll::SCROLL_US;
use scroll::{MAX_SCROLLS, Scroll};
use settle::Quiet;
pub(in crate::platform::windows) const SETTLED_QUIET_US: i64 = settle::QUIET_US;
use slot::{DropLog, Public, Selected, SlotOutcome, State};

const CHANNEL: usize = 64;
/// Confirmed saves queued for this owner; one step drains at most this many.
const SAVE_QUEUE: usize = readback::BURST_IMAGES;
const PUBLIC_SLOTS: usize = 128;
const NEXT_US: i64 = SETTLED_US;
const SETTLED_US: i64 = 10_000_000;
const OBSERVE_US: i64 = 2_000_000;

pub(super) struct Rest {
    pub reservation: Option<still_rows::Reservation>,
    pub at: SessionTimeUs,
    pub admission: AdmissionEpoch,
    pub geometry: GeometryId,
    pub proof: ForegroundAtReceipt,
    pub visit: Option<VisitBinding>,
    pub pointer: Option<PointerLink>,
}

pub(super) struct Save {
    pub reservation: Option<still_rows::Reservation>,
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

/// ProvisionalRequests is the sole publisher. The endpoint retained for
/// fixture saves only sends Save messages. Each update carries the current bounds together.
#[derive(Clone, Copy, Default)]
struct Signals {
    last_activity: i64,
    input_before: i64,
    // Input can resolve still registrations without certifying source coverage.
    rows_before: i64,
    last_action: i64,
}

#[derive(Clone)]
pub(super) struct Requests {
    commands: channel::Sender<Command>,
    saves: channel::Sender<Save>,
    latest: std::cell::Cell<Signals>,
    progress: channel::Sender<Signals>,
}

impl Requests {
    fn update(&self, select: impl FnOnce(&mut Signals) -> &mut i64, at: SessionTimeUs) {
        let mut latest = self.latest.get();
        let value = select(&mut latest);
        if at.0 <= *value { return; }
        *value = at.0;
        self.latest.set(latest);
        self.progress.send(latest);
    }

    pub fn recognized(&self, request: ProvisionalInputObservation, visit: Option<VisitBinding>, rows: EarlyRows,
        scroll_links: [Option<crate::package::journal::EventKey>; 2], raw_click: bool) {
        self.commands.send(Command::Opening(Opening { request, visit, raw_click, rows, scroll_links, #[cfg(any(test, feature = "dev-log"))] dispatched: Instant::now(),
            #[cfg(feature = "dev-log")]
            dispatched_session_us: super::clock::qpc().ok().and_then(crate::devlog::session_us),
        }));
    }

    pub fn input_progress(&self, before: SessionTimeUs, input_live: bool) {
        let mut latest = self.latest.get();
        if before.0 <= latest.rows_before && (!input_live || before.0 <= latest.input_before) { return; }
        latest.rows_before = latest.rows_before.max(before.0);
        if input_live { latest.input_before = latest.input_before.max(before.0); }
        self.latest.set(latest);
        self.progress.send(latest);
    }

    pub fn action(&self, at: SessionTimeUs) {
        self.update(|marks| &mut marks.last_action, at);
    }

    pub fn activity(&self, at: SessionTimeUs) {
        self.update(|marks| &mut marks.last_activity, at);
    }

    pub fn confirmed_save(&self, save: Save) -> bool {
        !matches!(self.saves.send_counted(save, |_| ()), channel::Delivery::Closed)
    }

    pub fn pointer_rest(&self, rest: Rest) {
        self.commands.send(Command::Rest(rest));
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

pub(super) struct Inputs {
    input: channel::Receiver<Command>,
    saves: channel::Receiver<Save>,
    marks: channel::Receiver<Signals>,
    rows: still_rows::Rows,
}

pub(super) struct Stills {
    again: bool,
    input: channel::Receiver<Command>,
    rows: still_rows::Rows,
    receipt: SessionTimeUs,
    saves: channel::Receiver<Save>,
    deferred: VecDeque<Command>,
    deferred_save: Option<Save>,
    #[cfg(any(test, feature = "dev-log"))]
    rejected_commands: u64,
    signals: Signals,
    marks: channel::Receiver<Signals>,
    seen_action: SessionTimeUs,
    observer: Observer,
    scrolls: Vec<Scroll>,
    copies: std::collections::HashMap<FrameId, FrameWork>,
    public: VecDeque<Public>,
    start: Option<Public>,
    quiet: Quiet,
    /// Development log of dropped slots (`dev-log` only).
    drop_log: DropLog,
    diagnostics: diagnostics::Diagnostics,
    #[cfg(any(test, feature = "dev-log"))]
    pub counters: crate::package::metadata::StillBufferCounters,
}

impl Stills {
    #[cfg(test)]
    pub(super) fn take_test_opening(&mut self) -> Option<ProvisionalInputObservation> {
        match self.input.try_recv().ok()? {
            Command::Opening(opening) => Some(opening.request),
            Command::Rest(_) => panic!("unexpected pointer rest"),
        }
    }

    #[cfg(test)]
    pub fn new(rows: still_rows::Rows, owner: Arc<Wake>) -> (Requests, Self) {
        let (requests, inputs) = Self::inputs(rows, owner);
        (requests, Self::open(inputs))
    }

    pub fn inputs(rows: still_rows::Rows, owner: Arc<Wake>) -> (Requests, Inputs) {
        let (send, input) = channel::channel(owner.clone());
        #[cfg(feature = "dev-log")]
        send.classify(&["Opening", "Rest"], |command| match command { Command::Opening(_) => 0, Command::Rest(_) => 1 });
        let (save_send, saves) = channel::channel(owner.clone());
        let (progress, marks) = channel::channel_with_capacity(owner, 1);
        (Requests { commands: send, saves: save_send, latest: Default::default(), progress },
            Inputs { input, saves, marks, rows })
    }

    pub fn open(inputs: Inputs) -> Self {
        let Inputs { input, saves, marks, rows } = inputs;
        let observer = Observer { activity: SessionTimeUs(0), at: SessionTimeUs(OBSERVE_US), frame: None, change: None };
        Self { again: false, input, rows, receipt: SessionTimeUs(0), saves, deferred: VecDeque::new(), deferred_save: None, #[cfg(any(test, feature = "dev-log"))] rejected_commands: 0, signals: Signals::default(), marks,
             seen_action: SessionTimeUs(0), observer, scrolls: Vec::with_capacity(MAX_SCROLLS), copies: Default::default(),
             public: VecDeque::with_capacity(PUBLIC_SLOTS), start: None,
             quiet: Quiet::default(), drop_log: DropLog::default(), diagnostics: Default::default(), #[cfg(any(test, feature = "dev-log"))] counters: Default::default() }
    }

    pub fn arm_start(&mut self, boundary: AdmissionBoundary, geometry: GeometryId) {
        let mut start = Public::new(Trigger::Start, Role::Image, boundary.time, geometry, boundary.epoch,
            State::Selected(Selected::Waiting));
        start.reservation = self.rows.reserve_public(boundary.time, None);
        self.start = Some(start);
    }

    pub fn step(
        &mut self, history: &FrameHistory, mode: &MonitorCapture, policy: &MediaSnapshot,
        config: &ResolvedCaptureConfig, admission: AdmissionEpoch, now: SessionTimeUs, png: &still_png::Inbox,
    ) -> Option<SessionTimeUs> {
        self.again = false;
        let step = Step { history, mode, policy, config, admission, now };
        if let Ok(latest) = self.marks.try_recv() { self.signals = latest; }
        let input_before = SessionTimeUs(self.signals.input_before);
        self.receipt = self.receipt.max(now);
        let action = SessionTimeUs(self.signals.last_action);
        if action > self.seen_action && action <= now {
            self.seen_action = action;
            self.quiet.invalidate(action);
        }
        self.start_step(history, self.receipt);
        self.drain_saves(step);
        let openings_drained = self.drain_commands(step);
        let interval = policy.still_interval(mode.geometry.id, mode.capture_epoch, admission, now, None);
        let input_before = openings_drained.then_some(input_before);
        let scroll_before = self.scroll_step(history, now, input_before);
        self.settle_step(step, interval, input_before);
        self.observe(step, interval);
        let before = self.work(history, &policy.bans, png, now);
        self.release_history(step, input_before);
        // Input can transfer a previously reserved action to this monitor.
        // Do not pass an unresolved input or a command still awaiting selection.
        (openings_drained && self.saves.is_empty() && self.deferred_save.is_none())
            .then(|| before.min(scroll_before).min(SessionTimeUs(self.signals.rows_before)))
    }

    /// Process due save notifications in arrival order.
    fn drain_saves(&mut self, step: Step<'_>) {
        let now = step.now;
        let mut serviced = 0;
        for _ in 0..SAVE_QUEUE {
            let Some(save) = self.deferred_save.take().or_else(|| self.saves.try_recv().ok()) else { break };
            if save.confirmation.time().recv_t_us > now {
                self.deferred_save = Some(save);
                break;
            }
            let at = save.confirmation.time().recv_t_us;
            let interval = step.receipt_interval(save.proof, save.visit, at);
            self.save_step(save, step, interval);
            serviced += 1;
        }
        self.again |= serviced == SAVE_QUEUE && !self.saves.is_empty();
    }

    /// Take recognized actions and pointer rests received by `now`. True when every command received by `now` was taken.
    fn drain_commands(&mut self, step: Step<'_>) -> bool {
        let now = step.now;
        // Input ran on this thread before selection. Only a genuinely future
        // receipt or a blocked stream needs to survive until another step.
        let deferred = self.deferred.len();
        for index in 0..deferred + channel::CAPACITY {
            let Some(command) = (if index < deferred { self.deferred.pop_front() }
                else { self.input.try_recv().ok() }) else { break };
            let at = command.received();
            if at > now || self.deferred.iter().skip(deferred.saturating_sub(index + 1)).any(|old| old.blocks(&command)) {
                if self.deferred.len() == CHANNEL {
                    self.deferred.pop_front();
                    #[cfg(any(test, feature = "dev-log"))]
                    { self.rejected_commands = self.rejected_commands.saturating_add(1); }
                }
                self.deferred.push_back(command);
                continue;
            }
            match command {
                Command::Opening(opening) => {
                    #[cfg(any(test, feature = "dev-log"))]
                    { self.counters.opening_queue_max_us = self.counters.opening_queue_max_us.max(
                        u64::try_from(opening.dispatched.elapsed().as_micros()).unwrap_or(u64::MAX)); }
                    #[cfg(any(test, feature = "dev-log"))]
                    { self.counters.receipt_to_handle_max_us = self.counters.receipt_to_handle_max_us.max(
                        now.0.saturating_sub(at.0).max(0) as u64); }
                    #[cfg(feature = "dev-log")]
                    if let Some(delay) = opening.dispatched_session_us.and_then(|dispatch|
                        u64::try_from(dispatch - i128::from(at.0)).ok())
                    {
                        self.counters.receipt_to_dispatch_max_us = Some(self.counters.receipt_to_dispatch_max_us.unwrap_or(0).max(delay));
                    }
                    self.select_action(opening, step);
                }
                Command::Rest(rest) => {
                    let interval = step.receipt_interval(rest.proof, rest.visit, at);
                    self.rest(rest, step, interval);
                }
            }
        }
        self.again |= !self.input.is_empty();
        self.deferred.is_empty() && self.input.is_empty()
    }

    fn start_step(&mut self, history: &FrameHistory, now: SessionTimeUs) {
        let Some(start) = self.start.as_mut() else { return };
        let eligible = |frame: &FrameMetadata| frame.admission == start.admission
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
        let selected = self.retain(first.unwrap_or(Err(Missing::NoEligibleFrame)));
        start.state = State::Selected(selected);
        self.enqueue_public(start);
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
                State::Selected(self.choose_latest(step.history, interval, at))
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
        self.enqueue_public(Public { interval, save: Some(save), reservation: command.reservation,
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
            if let Some(row) = rest.reservation { row.finish(slot.row(&outcome, &mut self.drop_log)); }
            return;
        };
        let selected = self.choose_latest(step.history, interval, rest.at);
        self.enqueue_public(Public { interval: Some(interval), pointer: rest.pointer, reservation: rest.reservation,
            ..Public::new(Trigger::PointerRest, Role::Image, rest.at, rest.geometry, admission, State::Selected(selected)) });
    }

    pub fn changed(&mut self, frame: &FrameMetadata) {
        let interval = Interval { geometry: frame.geometry.id, capture: frame.id.epoch,
            admission: frame.admission, elevated: frame.capture_source == crate::package::metadata::SelectedSourceKind::Elevated };
        self.observer.change = Some((interval, frame.source_t_us));
    }

    fn observe(&mut self, step: Step<'_>, interval: Option<Interval>) {
        let now = step.now;
        let activity = SessionTimeUs(self.signals.last_activity);
        if activity > self.observer.activity {
            self.observer.activity = activity;
            self.observer.at = SessionTimeUs(activity.0.saturating_add(OBSERVE_US));
        }
        if now < self.observer.at { return; }
        self.observer.at = SessionTimeUs(now.0.saturating_add(OBSERVE_US));
        let Some(interval) = interval else { return };
        let changed = self.observer.change.is_some_and(|(scope, at)| scope == interval && now.0.saturating_sub(at.0) <= OBSERVE_US);
        if !changed { return; }
        let selected = {
            let Some(frame) = still_time::latest(step.history, interval, now) else { return };
            if Some(frame.metadata.id) == self.observer.frame { return; }
            self.observer.frame = Some(frame.metadata.id);
            self.retain(Ok(frame))
        };
        self.push_public(Public { interval: Some(interval),
            ..Public::new(Trigger::Observe, Role::Image, now, step.mode.geometry.id, step.admission, State::Selected(selected)) });
    }

    fn choose_latest(&mut self, history: &FrameHistory, interval: Interval, cutoff: SessionTimeUs) -> Selected {
        let candidate = still_time::latest(history, interval, cutoff).ok_or(Missing::NoEligibleFrame);
        self.retain(candidate)
    }

    fn retain(&mut self, frame: Result<&NativeFrame, Missing>) -> Selected {
        let frame = match frame { Ok(frame) => frame, Err(reason) => return Selected::Missing(reason) };
        Selected::Retained(frame.metadata.id)
    }

    fn select_next(&mut self, history: &FrameHistory, interval: Interval, end: SessionTimeUs) -> Selected {
        match still_time::next(history, interval, end) {
            Ok(None) => Selected::AwaitNext(history.records.back().map(|frame| frame.metadata.id)),
            Ok(Some(frame)) => self.retain(Ok(frame)),
            Err(reason) => Selected::Missing(reason),
        }
    }

    fn push_public(&mut self, mut slot: Public) {
        slot.reservation = self.rows.reserve_public(self.receipt, slot.link.take());
        self.enqueue_public(slot);
    }

    fn enqueue_public(&mut self, slot: Public) {
        if self.public.len() >= PUBLIC_SLOTS { self.public.pop_front(); }
        self.public.push_back(slot);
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
            if matches!((&slot.trigger, &slot.state), (Trigger::Next, State::Selected(Selected::Retained(_)))) {
                // Preserve the first closure reason across repeated prefix-drain passes.
                slot.closed_selection.get_or_insert((prefix, reason));
            } else if slot.closed_selection.is_none() && slot.unselected() {
                slot.state = State::dropped(reason);
            }
        }
    }

    /// Retain existing choices and close unselected requests for the old geometry.
    /// No new request may select a replacement from the next geometry.
    fn finish_geometry_selections(&mut self, current: Option<GeometryId>) {
        self.quiet.reset();
        for slot in &mut self.public {
            if current == Some(slot.geometry) { continue; }
            if slot.unselected() {
                slot.state = State::dropped(DropReason::GeometryChangedBeforeSelection);
            }
        }
        if let Some(mut start) = self.start.take() {
            if start.unselected() {
                start.state = State::dropped(DropReason::GeometryChangedBeforeStartFrame);
            }
            self.enqueue_public(start);
        }
        for scroll in std::mem::take(&mut self.scrolls) {
            self.drop_scroll(scroll, DropReason::GeometryChangedBeforeScrollEnd);
        }
    }

    pub fn geometry_changed(&mut self, geometry: GeometryId) {
        self.finish_geometry_selections(Some(geometry));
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
            start.state = State::dropped(reason);
            self.enqueue_public(start);
        }
        self.observer.reset();
        self.observer.at = SessionTimeUs(cutoff.time.0.saturating_add(OBSERVE_US));
    }

    /// The final still at Stop: the latest covered frame of the capture epoch
    /// before the admitted prefix.
    fn select_final(&mut self, prefix: AdmissionBoundary, cutoff: AdmissionBoundary, history: &FrameHistory,
        mode: &MonitorCapture, capture_available: bool,
    ) {
        let scope = Interval { geometry: mode.geometry.id, capture: mode.capture_epoch, admission: prefix.epoch, elevated: false };
        let state = if !capture_available {
            State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch)
        } else {
            let candidate = history.last_matching(|frame| super::readback_selection::final_frame(frame, scope, prefix.time));
            #[cfg(feature = "dev-log")]
            {
                let id = candidate.map(|frame| frame.metadata.id);
                let newest = id.is_some_and(|id| history.records.back().is_some_and(|last| last.metadata.id == id));
                let present = id.is_some_and(|id| self.copies.contains_key(&id));
                crate::devlog::devlog!("still_final", "monitor={} records={} candidate={} newest={} work_present={} released_by_ban={}",
                    mode.geometry.id.monitor.0, history.records.len(), id.is_some(), newest, present,
                    newest && self.diagnostics.newest_released_by_ban);
            }
            candidate.map_or_else(|| State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch),
                    |frame| State::Selected(self.retain(Ok(frame))))
        };
        self.push_public(Public::new(Trigger::Final, Role::Image, cutoff.time, mode.geometry.id, prefix.epoch, state));
    }

    /// End every queued confirmed save with `reason`.
    fn drop_queued_saves(&mut self, reason: DropReason) {
        while let Some(command) = self.deferred_save.take().or_else(|| self.saves.try_recv().ok()) {
            let save = command.confirmation;
            let (trigger, role) = save_slot(save.kind());
            let at = save.time().recv_t_us;
            self.enqueue_public(Public { save: Some(save), reservation: command.reservation,
                ..Public::new(trigger, role, at, command.geometry, command.admission, State::dropped(reason)) });
        }
    }

    pub fn prefix_processed(&mut self, cutoff: AdmissionBoundary) -> bool {
        if let Ok(latest) = self.marks.try_recv() { self.signals = latest; }
        self.signals.input_before > cutoff.time.0
    }

    pub fn finish_input_prefix(&mut self, cutoff: AdmissionBoundary, history: &FrameHistory, mode: &MonitorCapture,
        policy: &MediaSnapshot, config: &ResolvedCaptureConfig, certified: bool, stopping: bool) {
        let step = Step { history, mode, policy, config, admission: cutoff.epoch, now: cutoff.time };
        self.start_step(history, cutoff.time);
        self.select_waiting(history, cutoff.time);
        self.drain_saves(Step { now: SessionTimeUs(cutoff.time.0.saturating_sub(1)), ..step });
        // The producer has closed the prefix. Consume deferred receipts and
        // then the remaining input directly, without staging another batch.
        while let Some(command) = self.deferred.pop_front().or_else(|| self.input.try_recv().ok()) {
            if command.received() >= cutoff.time { continue; }
            match command {
                Command::Opening(opening) => self.select_action(opening, step),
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
        self.close_selection(cutoff, DropReason::AdmissionClosedBeforeSelection);
    }

    pub fn advance_rows(&self, before: SessionTimeUs, work_until: Option<std::time::Instant>) {
        self.rows.advance_work(before, work_until);
    }

    pub fn advance_boundary(&self, at: SessionTimeUs) {
        self.rows.advance(SessionTimeUs(at.0.saturating_add(1)));
    }

    /// Close selection at retirement. Delivered work stays with the CPU owner.
    pub fn prepare_epoch_end(&mut self) {
        self.finish_geometry_selections(None);
    }

    pub fn flush_diagnostics(&mut self) {
        self.diagnostics.flush();
        #[cfg(feature = "dev-log")]
        crate::devlog::batch(|batch| {
            for op in self.input.operation_counts() { crate::devlog::devlog!(batch; "fifo", "still_command={op:?}"); }
            crate::devlog::devlog!(batch; "stills", "commands={:?} saves={:?} owner_rejected_commands={}",
                self.input.counts(), self.saves.counts(), self.rejected_commands);
        });
    }
    pub fn drained(&self) -> bool {
        self.public.is_empty()
    }
}


#[cfg(test)]
mod scheduling_tests {
    use super::*;
    use crate::{capture::{input::WheelAxis, observation::ProvisionalInputKind}, protocol::{
        DeviceId, Evidence, ObservationId, RecordTime, UnavailableReason,
    }};

    pub(super) fn opening(kind: ProvisionalInputKind, device: u64, at: i64) -> Command {
        let (_, mut lanes, _worker) = still_png::Worker::new(1);
        let rows = EarlyRows::reserve(&lanes.remove(0), SessionTimeUs(at), kind);
        Command::Opening(Opening { request: ProvisionalInputObservation {
            id: ObservationId(at as u64), admission: AdmissionEpoch(1),
            time: RecordTime { recv_t_us: SessionTimeUs(at), source_t_us: None, source_uncertainty_us: None, coarse: None },
            kind, geometry: Evidence::Unavailable(UnavailableReason::NotObserved),
            device: Some(DeviceId(device)),
            foreground_at_receipt: None,
        }, visit: None, raw_click: false, rows, scroll_links: [None, None], dispatched: std::time::Instant::now(),
            #[cfg(feature = "dev-log")] dispatched_session_us: None,
        })
    }

    #[test]
    fn geometry_retirement_consumes_ready_pixels_without_waiting_for_other_tickets() {
        use crate::protocol::{GeometryEpoch, QpcTick};
        for replace_pool in [false, true] {
            let (_, mut rows, _worker) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let pixels = readback::fixture_pixels(1);
            let meta = pixels.metadata.clone();
            stills.remember(meta.clone().into());
            stills.receive_copy(meta.id, Ok(pixels));
            let ready = || State::Selected(Selected::Retained(meta.id));
            let at = SessionTimeUs(1);
            stills.arm_start(AdmissionBoundary { epoch: meta.admission, qpc: QpcTick(1), time: at }, meta.geometry.id);
            stills.start.as_mut().unwrap().reservation = None;
            stills.start.as_mut().unwrap().state = ready();
            for state in [ready(), State::Selected(Selected::AwaitNext(Some(meta.id)))] {
                stills.public.push_back(Public::new(Trigger::Next, Role::Image, at, meta.geometry.id, meta.admission, state));
            }
            if replace_pool {
                stills.prepare_epoch_end();
            } else {
                stills.geometry_changed(GeometryId { epoch: GeometryEpoch(2), ..meta.geometry.id });
            }
            assert!(stills.start.is_none());
            assert!(stills.public[2].reservation.is_none());
            assert!(matches!(stills.public[1].state,
                State::Done(SlotOutcome::Dropped { reason: DropReason::GeometryChangedBeforeSelection })));
            for index in [0, 2] {
                assert!(matches!(stills.public[index].state, State::Selected(Selected::Retained(id)) if id == meta.id));
            }
            assert_eq!(stills.copies.len(), 1);
        }
    }

    #[test]
    fn closing_selection_checks_settled_confirmation_against_admission() {
        use crate::protocol::{GeometryEpoch, MonitorId, QpcTick};
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let geometry = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) };
        let prefix = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(100), time: SessionTimeUs(100) };
        for confirmed in [99, 100, 101] {
            let state = State::Done(SlotOutcome::Saved { image: None, deduplicated: false });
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
    fn later_progress_preserves_action_and_activity_maxima() {
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let capture = Arc::new(Wake::default());
        let (requests, mut stills) = Stills::new(rows.remove(0), capture.clone());
        requests.activity(SessionTimeUs(40));
        assert!(capture.take());
        requests.action(SessionTimeUs(30));
        assert!(capture.take());
        requests.action(SessionTimeUs(25));
        assert!(!capture.take());
        requests.input_progress(SessionTimeUs(60), true);
        assert!(capture.take());
        let marks = stills.marks.try_recv().unwrap();
        assert_eq!((marks.last_activity, marks.last_action, marks.input_before, marks.rows_before), (40, 30, 60, 60));
        requests.input_progress(SessionTimeUs(80), false);
        let marks = stills.marks.try_recv().unwrap();
        assert_eq!((marks.input_before, marks.rows_before), (60, 80));
    }

    pub(super) fn command_fixture() -> (MonitorCapture, FrameHistory) {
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
        (mode, history)
    }

    #[cfg(feature = "dev-log")]
    #[test]
    fn r17_final_reports_ban_release_without_capacity_loss() {
        use super::super::context::FramePolicy;
        let worker = super::super::controller::WorkerSession::still_fixture(std::env::temp_dir());
        let (mode, mut history) = command_fixture();
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let owner = FramePolicy::default();
        let mut policy = owner.connect_media(Default::default());
        let pixels = readback::fixture_pixels(1);
        let id = pixels.metadata.id;
        let admission = pixels.metadata.admission;
        let at = pixels.metadata.source_t_us;
        let cutoff = AdmissionBoundary { epoch: admission, qpc: crate::protocol::QpcTick(100_000), time: SessionTimeUs(100_000) };
        history.records.push_back(NativeFrame::record(pixels.metadata.clone().into()));
        stills.remember(pixels.metadata.clone().into());
        stills.receive_copy(id, Ok(pixels));
        assert!(stills.copies.contains_key(&id));
        // A late ban with a known end still releases the ready payload.
        let window = super::super::context::identity::WindowProcess {
            window: crate::protocol::WindowId(1), thread: std::num::NonZeroU32::MIN,
            process: crate::protocol::ipc::ProcessInstance { pid: std::num::NonZeroU32::MIN, creation_filetime: 5 },
        };
        let start = AdmissionBoundary { epoch: admission, qpc: crate::protocol::QpcTick(0), time: SessionTimeUs(0) };
        owner.publish(Some(window), cutoff.time, start, false);
        owner.foreground_unavailable_at(Some(at));
        stills.release_history(Step { history: &history, mode: &mode, policy: policy.latest(),
            config: worker.config(), admission, now: cutoff.time }, None);
        assert!(!stills.copies.contains_key(&id));
        let log = crate::devlog::capture_fixture(|| stills.select_final(cutoff, cutoff, &history, &mode, true));
        assert!(log.contains("candidate=true newest=true work_present=false released_by_ban=true"), "{log}");
        stills.remember(readback::fixture_pixels(2).metadata.into());
        assert!(!stills.diagnostics.newest_released_by_ban);
    }

    #[test]
    fn late_action_uses_occurrence_for_the_ban_and_receipt_for_the_row() {
        use super::super::context::{FramePolicy, identity::WindowProcess};
        use crate::protocol::{QpcTick, WindowId, ipc::ProcessInstance};
        use std::num::NonZeroU32;

        let worker = super::super::controller::WorkerSession::still_fixture(std::env::temp_dir());
        let (mode, history) = command_fixture();
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
        let owner = FramePolicy::default();
        let mut policy = owner.connect_media(Default::default());
        let boundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) };
        let a = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 } };
        let b = WindowProcess { window: WindowId(2), process: ProcessInstance { creation_filetime: 6, ..a.process }, ..a };
        owner.publish(Some(a), SessionTimeUs(10), boundary, false);
        owner.publish(Some(b), SessionTimeUs(50), boundary, false);
        owner.foreground_unavailable_at(Some(SessionTimeUs(35)));
        // A late ban covers [35, 50). All actions share a receipt timestamp.
        for (index, (source, window, allowed)) in [
            (Some(34), a, true), (Some(35), a, false), (Some(50), b, true), (None, b, true),
        ].into_iter().enumerate() {
            if index == 2 { owner.publish(Some(a), SessionTimeUs(65), boundary, false); }
            let Command::Opening(mut item) = opening(ProvisionalInputKind::PreAction, 1, 60) else { unreachable!() };
            item.request.id = ObservationId(index as u64 + 1);
            item.request.geometry = Evidence::Observed(mode.geometry.id);
            item.request.foreground_at_receipt = Some(ForegroundAtReceipt {
                window: window.window, process: window.process, focus: None,
            });
            item.request.time.source_t_us = source.map(SessionTimeUs);
            let select = || stills.select_action(item, Step { history: &history, mode: &mode, policy: policy.latest(),
                config: worker.config(), admission: boundary.epoch, now: SessionTimeUs(70) });
            #[cfg(feature = "dev-log")]
            {
                let log = crate::devlog::capture_fixture(select);
                assert_eq!(log.contains("selector=opening result=no_matching_interval"), !allowed, "{log}");
                if !allowed {
                    assert!(log.contains("recv_us=60 at_us=35 proof=true elevated=false open_foreground=false open_admission=false closed_ban=true"), "{log}");
                }
            }
            #[cfg(not(feature = "dev-log"))]
            select();
            for _ in 0..2 {
                let slot = stills.public.pop_front().unwrap();
                assert_eq!(slot.at, SessionTimeUs(60));
                assert_eq!(slot.interval.is_some(), allowed);
            }
        }
    }

    #[test]
    fn future_commands_evict_oldest_at_both_fifo_limits() {
        let (_, mut rows, _worker) = still_png::Worker::new(1);
        let (requests, mut stills) = Stills::new(rows.remove(0), Default::default());
        let push = |id| {
            assert!(!matches!(requests.commands.send_counted(opening(ProvisionalInputKind::PreAction, 1, id), |_| ()), channel::Delivery::Closed));
        };
        for id in 0..12 { push(id); }
        let worker = super::super::controller::WorkerSession::still_fixture(std::env::temp_dir());
        let (mode, history) = command_fixture();
        let mut policy = super::super::context::FramePolicy::default().connect_media(Default::default());
        let step = Step { history: &history, mode: &mode, policy: policy.latest(), config: worker.config(),
            admission: AdmissionEpoch(1), now: SessionTimeUs(0) };
        assert!(!stills.drain_commands(step));
        assert_eq!(stills.deferred.len(), channel::CAPACITY);
        #[cfg(feature = "dev-log")]
        assert_eq!(requests.commands.counts().evicted, 2);
        for id in 12..=66 { push(id); assert!(!stills.drain_commands(step)); }
        assert!(stills.input.is_empty());
        assert_eq!(stills.rejected_commands, 1);
        let ids = stills.deferred.iter().map(|command| {
            let Command::Opening(item) = command else { panic!("expected opening") };
            item.request.time.recv_t_us.0
        }).collect::<Vec<_>>();
        assert_eq!(ids, (3..=66).collect::<Vec<_>>());

        // The surviving queue is already bounded. Process every due action,
        // including the ninth, while leaving future receipts in order.
        let step = Step { now: SessionTimeUs(63), ..step };
        assert!(!stills.drain_commands(step));
        assert_eq!(stills.deferred.iter().map(|command| command.received().0).collect::<Vec<_>>(), [64, 65, 66]);
        assert!(stills.drain_commands(Step { now: SessionTimeUs(66), ..step }));
        assert!(stills.deferred.is_empty());
        assert_eq!(stills.counters.receipt_to_handle_max_us, 60);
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
    pub(super) fn fixture_try_select(&mut self, history: &FrameHistory, metadata: &FrameMetadata) -> bool {
        let interval = super::still_time::Interval { geometry: metadata.geometry.id, capture: metadata.id.epoch,
            admission: metadata.admission, elevated: metadata.capture_source == crate::package::metadata::SelectedSourceKind::Elevated };
        let at = SessionTimeUs(metadata.source_t_us.0 - 1);
        let selected = self.select_next(history, interval, at);
        let retained = matches!(selected, slot::Selected::Retained(_));
        let mut slot = slot::Public::new(slot::Trigger::Next, slot::Role::Image, at,
            metadata.geometry.id, metadata.admission, slot::State::Selected(selected));
        slot.interval = Some(interval);
        self.public.push_back(slot);
        retained
    }
}
