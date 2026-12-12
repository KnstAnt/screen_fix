//! The controller's thread-local session facts, grouped by the event
//! that resets each group.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Instant,
};

use crate::{
    package::{
        diagnostics::Failure, journal::HealthRecord, metadata::{ClockAnchor, SourceEvidence}, outcome::HealthKind,
    },
    platform::windows::{clock, preflight::ForegroundApproval},
    protocol::{AdmissionEpoch, ClockOrigin, MessageTickAnchor, MonitorId, QpcTick, SessionTimeUs},
    session::{
        AdmissionBoundary, PauseReason, SessionPhase, SessionStatus,
        fault::{FaultClass, FaultLog, FaultReport},
        hotkey::{ControlLoss, ControlNotice, RecorderAction},
    },
};

use super::{
    AwakeMark,
    source::{SelectedInterval, SelectedSource},
    worker::PauseProducer,
};

const MAX_CONTROL_NOTICES: usize = 32;

/// The controller's lifecycle state machine. `status.phase` is the state; the
/// groups below are its associated data. Only the controller thread changes
/// the phase, the boundaries and the clock facts.
///
/// States and transitions (`SessionPhase`):
/// - `Starting` → `Recording` in `start`: the clock origin is set, `opened`
///   holds the first admission boundary and the source is selected.
/// - `Recording` → `Paused` in `set_pause`, when the pause reasons become
///   non-empty: `closed` holds the pause cutoff and `pause.prefix` restarts
///   for it.
/// - `Paused` → `Recording` in `resume`, once every producer finished the
///   pause at `closed`: `opened` holds the new admission epoch; `closed` and
///   `pause.suspend` are cleared.
/// - `Starting | Recording | Paused` → `Stopping` in `stop`: `bounds.stop`
///   holds the stop boundary (and `closed` when stopping while recording);
///   `stop_deadline` and `segment_deadline` are bounded by the Stop budget.
/// - `Stopping` → `Finished` or `Failed` when the controller returns.
///
/// Latches:
/// - `Lifecycle::stop`: Stop was requested; one-way, set only through
///   `Lifecycle::latch_stop`: by `request_stop` (a UI Stop, an indicator
///   failure, an attempt failure in `report_fault`), by the Stop hotkey, by a
///   source failure (`stop_for_source_failure`, `required_elevated_hook_failed`,
///   `commit_startup_source_failure`) and by session end.
/// - `clock.failed`: the clock or a boundary sample failed; one-way. It ends
///   source activity and refuses Complete publication.
/// - `source.change`: the admitted source must change at the next boundary;
///   latched by the controller, cleared by `select_source` on reopening.
/// - `complete_publication`: `Awaiting` → `Authorized` or `Expired`; one-way.
/// - `bounds.closed` / `bounds.opened`: the current closing and opening boundaries.
/// - `pause.suspend`, `segment_deadline`: suspend and Stop bounds on video
///   finalization (D-5 A); suspend data is read only through `suspend_marks`.
/// - `reports.faults`: the fault log; its first attempt failure decides the
///   outcome (§6.2).
#[derive(Default)]
pub(super) struct Facts {
    pub(super) first_attempt: std::sync::Arc<std::sync::OnceLock<FaultReport>>,
    /// The UI status. `Facts::status_view` adds the fields derived from the
    /// other facts.
    pub(super) status: SessionStatus,
    pub(super) bounds: Boundaries,
    pub(super) clock: ClockFacts,
    pub(super) pause: PauseFacts,
    pub(super) source: SourceFacts,
    pub(super) reports: Reports,
    pub(super) stop_deadline: Option<Instant>,
    /// Useful-progress bounds for selected still work; separate from video/input.
    pub(super) still_periods: BTreeMap<MonitorId, (AdmissionEpoch, QpcTick, bool, bool)>,
    pub(super) still_drains: BTreeMap<MonitorId, Instant>,
    pub(super) still_finalization_until: Option<Instant>,
    pub(super) session_end_deadline: Option<Instant>,
    pub(super) complete_publication: CompletePublication,
    pub(super) completed_prefix: Option<AdmissionBoundary>,
    /// Only the joined recording worker enters repair; never reopens admission.
    pub(super) repair: Option<Repair>,
    /// The Stop and session-end bound on segment finalization and
    /// verification. Suspend never sets it (D-5 A).
    pub(super) segment_deadline: Option<Instant>,
}

/// The session clock and the admission boundaries.
#[derive(Default)]
pub(super) struct Boundaries {
    pub(super) origin: std::sync::Arc<std::sync::OnceLock<ClockOrigin>>,
    /// The current opening boundary.
    pub(super) opened: Option<AdmissionBoundary>,
    /// The current closing boundary: the pause cutoff, or the Stop boundary
    /// when Stop arrived while recording.
    pub(super) closed: Option<AdmissionBoundary>,
    /// Message tick mapping at the current cutoff, retained through a paused Stop.
    pub(super) closing_tick_anchor: Option<MessageTickAnchor>,
    pub(super) stop: Option<AdmissionBoundary>,
}

/// Clock samples for the attempt's manifest clock.
#[derive(Default)]
pub(super) struct ClockFacts {
    pub(super) utc_anchors: Vec<ClockAnchor>,
    pub(super) tick_anchor: Option<MessageTickAnchor>,
    pub(super) failed: bool,
}

#[derive(Default)]
pub(super) struct PauseFacts {
    /// The active pause reasons: the only record of them. The status view
    /// lists them in this order.
    pub(super) reasons: BTreeSet<PauseReason>,
    /// The current pause's producer prefix; replaced when a pause begins.
    pub(super) prefix: PausePrefix,
    /// Cleared when the pause reopens or every video producer finished.
    pub(super) suspend: SuspendBound,
}

/// The producers' progress on one pause cutoff. It stays readable after the
/// pause reopens, until the next pause begins.
#[derive(Default)]
pub(super) struct PausePrefix {
    /// The producers that finished their prefix at the cutoff.
    pub(super) finished: BTreeSet<PauseProducer>,
    /// Media close precedes row delivery and the video producer's pause certificate.
    pub(super) video: BTreeMap<MonitorId, Instant>,
    pub(super) video_ranges: BTreeSet<MonitorId>,
    /// The cutoff whose input prefix the input pump closed.
    pub(super) input: Option<AdmissionBoundary>,
    /// Every reason that held during the pause interval.
    pub(super) reasons: BTreeSet<PauseReason>,
    /// The pause start and the suspend sequence read after it. The pause
    /// bound is measured with sleep excluded and never across an unknown suspend.
    pub(super) started: Option<AwakeMark>,
}

/// The suspend bounds of a pause that began with sleep (D-5 A).
#[derive(Default)]
pub(super) struct SuspendBound {
    /// Check the segment deadline once for this sleep pause.
    pub(super) watch_segments: bool,
    /// Deadline measured from the suspend callback, also used for elevated cleanup.
    pub(super) cleanup: Option<Instant>,
}

/// Source selection and its evidence.
#[derive(Default)]
pub(super) struct SourceFacts {
    /// The latest admission epoch handed out.
    pub(super) epoch: u64,
    /// The admitted epoch whose source is the elevated collector.
    pub(super) elevated_epoch: Option<AdmissionEpoch>,
    change: bool,
    change_input: Option<super::super::pipeline::channel::Receiver<()>>,
    pub(super) preparation: Option<std::sync::Arc<super::source::SourceChange>>,
    pub(super) ready: Option<SelectedSource>,
    pub(super) startup_target: Option<ForegroundApproval>,
    pub(super) evidence: SourceEvidence,
    pub(super) intervals: Vec<SelectedInterval>,
}

impl SourceFacts {
    pub(super) fn open_change_input(&mut self, epoch: AdmissionEpoch) -> super::source::SourceChange {
        let (send, receive) = super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
        self.change_input = Some(receive);
        super::source::SourceChange { epoch, send }
    }

    // Before the controller consumes the request, admission must already be
    // closed. Receipt and latching happen under the same controller guard.
    pub(super) fn changing(&self) -> bool {
        self.change || self.change_pending()
    }

    pub(super) fn change_pending(&self) -> bool {
        self.change_input.as_ref().is_some_and(|input| !input.is_empty())
    }

    pub(super) fn activate(&mut self, epoch: AdmissionEpoch) -> super::source::SourceChange {
        self.ready = None;
        let prepared = self.preparation.take();
        self.change = false;
        prepared.as_deref().filter(|change| change.epoch == epoch).cloned().unwrap_or_else(|| self.open_change_input(epoch))
    }

    /// Every elevated pause requires a new preparation. Retire this endpoint
    /// immediately so outstanding reads cannot survive until the next opening.
    pub(super) fn close_elevated(&mut self, epoch: AdmissionEpoch) {
        if self.elevated_epoch == Some(epoch) && self.preparation.is_none() {
            self.receive_change();
            self.change_input = None;
        }
    }

    pub(super) fn receive_change(&mut self) -> bool {
        if self.preparation.is_none() && self.change_input.as_mut().is_some_and(|input| input.try_recv().is_ok()) {
            self.change = true;
        }
        self.change
    }

    /// Drop the pending source preparation and the source it selected.
    pub(super) fn cancel_preparation(&mut self, lifecycle: &super::lifecycle::Lifecycle) {
        self.ready = None;
        if let Some(pending) = self.preparation.take() {
            self.change_input = None;
            lifecycle.pipeline_notify().publish_input_boundary(super::super::pipeline::Boundaries {
                cancelled_preparation: Some(pending.epoch), ..Default::default()
            });
        }
    }
}

/// Failures and health conditions for the attempt's report.
#[derive(Default)]
pub(super) struct Reports {
    /// Capture and video health conditions for the context stream, in report order.
    pub(super) context_health: Option<crate::package::journal::CaptureHealthSender>,
    /// Conditions beyond `MAX_CAPTURE_HEALTH`, counted in the manifest health block.
    pub(super) omitted_health: u64,
    /// Attempt failures and activity losses in report order (§6.2).
    pub(super) faults: FaultLog,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CompletePublication {
    #[default]
    Awaiting,
    Expired,
    Authorized,
}

#[derive(Default)]
pub(in crate::platform::windows) struct ControlPrefix {
    notices: VecDeque<ControlNotice>,
    stop: Option<ControlNotice>,
    pub before: Option<QpcTick>,
    pub loss: Option<ControlLoss>,
    pub failed: bool,
}

impl From<ControlNotice> for ControlPrefix {
    fn from(notice: ControlNotice) -> Self {
        let mut batch = Self::default();
        batch.push(notice);
        batch
    }
}

impl ControlPrefix {
    pub(super) fn push(&mut self, notice: ControlNotice) {
        if self.notices.len() < MAX_CONTROL_NOTICES {
            self.notices.push_back(notice);
        } else if notice.activation.action == RecorderAction::Stop && self.stop.is_none() {
            self.stop = Some(notice);
        } else {
            ControlLoss::record(&mut self.loss, notice.activation.at);
        }
    }

    pub(super) fn publish(self, sender: &super::super::pipeline::channel::Sender<Self>) {
        sender.send_merged(self, |new, mut old| {
            let recent = std::mem::take(new);
            old.before = recent.before.or(old.before);
            old.failed |= recent.failed;
            if let Some(loss) = recent.loss { ControlLoss::merge(&mut old.loss, loss); }
            for notice in recent.notices.into_iter().chain(recent.stop) { old.push(notice); }
            *new = old;
        });
    }

    pub fn notices(&self) -> impl Iterator<Item = ControlNotice> + '_ {
        self.notices.iter().copied().chain(self.stop)
    }

}

pub(in crate::platform::windows) struct ControlInbox {
    receive: super::super::pipeline::channel::Receiver<ControlPrefix>,
    before: Option<QpcTick>,
    failed: bool,
}

impl ControlInbox {
    pub(super) fn new(receive: super::super::pipeline::channel::Receiver<ControlPrefix>) -> Self {
        Self { receive, before: None, failed: false }
    }

    pub fn take(&mut self) -> ControlPrefix {
        let mut batch = self.receive.try_recv().unwrap_or_default();
        self.before = batch.before.or(self.before);
        self.failed |= batch.failed;
        batch.before = self.before;
        batch.failed = self.failed;
        batch
    }
}

#[cfg(test)]
mod control_delivery_tests {
    use super::*;
    use crate::{protocol::MessageTickMs, session::hotkey::{ControlOutcome, HotkeyActivation}};

    #[test]
    fn closing_input_takes_pending_hotkey_outcomes_once_in_receipt_order() {
        let (send, receive) = super::super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
        let mut inbox = ControlInbox::new(receive);
        let outcomes = [
            (RecorderAction::Checkpoint, ControlOutcome::CheckpointRequested),
            (RecorderAction::Stop, ControlOutcome::StopRequested),
            (RecorderAction::Checkpoint, ControlOutcome::AlreadyStopping),
        ];
        for (i, (action, outcome)) in outcomes.into_iter().enumerate() {
            ControlPrefix::from(ControlNotice { activation: HotkeyActivation { action, sequence: i as u64,
                at: QpcTick(10 + i as i64), message_tick: MessageTickMs(i as u32), virtual_key: 0 }, outcome }).publish(&send);
        }
        let batch = inbox.take();
        assert_eq!(batch.notices().map(|n| (n.activation.action, n.outcome)).collect::<Vec<_>>(), outcomes);
        assert_eq!(batch.notices().map(|n| n.activation.at.0).collect::<Vec<_>>(), [10, 11, 12]);
        assert!(inbox.take().notices().next().is_none());
    }

    #[test]
    fn repeated_start_and_reserved_stop_reach_context_in_order() {
        let (send, receive) = super::super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
        let mut inbox = ControlInbox::new(receive);
        for sequence in 0..MAX_CONTROL_NOTICES as u64 + 2 {
            let stop = sequence == MAX_CONTROL_NOTICES as u64 + 1;
            let action = if stop { RecorderAction::Stop } else { RecorderAction::Start };
            let outcome = if stop { ControlOutcome::StopRequested } else { ControlOutcome::AlreadyStartingOrRecording };
            let mut prefix = ControlPrefix::default();
            prefix.push(ControlNotice { activation: HotkeyActivation { action, sequence, at: QpcTick(sequence as i64),
                message_tick: MessageTickMs(sequence as u32), virtual_key: 0 }, outcome });
            prefix.publish(&send);
        }
        let mut status = ControlPrefix::default();
        status.before = Some(QpcTick(100));
        status.failed = true;
        status.publish(&send);
        let batch = inbox.take();
        let loss = batch.loss.unwrap();
        assert_eq!((loss.first, loss.last, loss.count), (QpcTick(32), QpcTick(32), Some(1)));
        let notices: Vec<_> = batch.notices().collect();
        assert_eq!(notices.len(), MAX_CONTROL_NOTICES + 1);
        for (i, notice) in notices[..MAX_CONTROL_NOTICES].iter().enumerate() {
            assert_eq!(notice.outcome, ControlOutcome::AlreadyStartingOrRecording);
            assert_eq!(notice.activation.sequence, i as u64);
            assert_eq!(notice.activation.at, QpcTick(i as i64));
        }
        assert_eq!(notices[MAX_CONTROL_NOTICES].outcome, ControlOutcome::StopRequested);
        let next = inbox.take();
        assert_eq!(next.before, Some(QpcTick(100)));
        assert!(next.failed && next.loss.is_none() && next.notices().next().is_none());
    }
}

pub(super) struct Repair {
    pub(super) first_suspend: std::sync::Arc<std::sync::OnceLock<Instant>>,
    pub(super) hard_deadline: Option<Instant>,
    pub(super) verified_revision: Option<u64>,
}

impl Facts {
    pub(super) fn attempt_clock(&self) -> Option<crate::package::metadata::AttemptClock> {
        Some(crate::package::metadata::AttemptClock {
            origin: self.bounds.origin.get().copied()?,
            utc_anchors: self.clock.utc_anchors.clone(),
            stop: self.bounds.stop,
            last_admitted_boundary: self.bounds.closed,
        })
    }

    pub(super) fn apply_still_drain(&mut self, update: super::StillDrainUpdate) {
        let period = (update.cutoff.epoch, update.cutoff.qpc, update.stopping, update.finished);
        if self.still_periods.get(&update.monitor).is_some_and(|last| *last > period) { return; }
        let previous = self.still_periods.insert(update.monitor, period);
        let same = previous.is_some_and(|(epoch, qpc, stopping, _)| (epoch, qpc, stopping) == (period.0, period.1, period.2));
        if !same { self.still_drains.remove(&update.monitor); }
        let until = if update.finished {
            if self.still_drains.remove(&update.monitor).is_none() { return; }
            update.at + std::time::Duration::from_secs(10)
        } else {
            *self.still_drains.entry(update.monitor).and_modify(|at| *at = (*at).max(update.at)).or_insert(update.at)
        };
        self.still_finalization_until = Some(self.still_finalization_until.map_or(until, |at| at.max(until)));
    }

    pub(super) fn drain_limits(&self) -> super::super::pipeline::DrainLimits {
        super::super::pipeline::DrainLimits {
            stop: self.stop_deadline,
            segment: self.segment_deadline,
            forced: self.session_end_deadline.into_iter().chain(self.pause.suspend.cleanup).min(),
            finalization: self.finalization_deadline(),
        }
    }

    pub(super) fn finalization_deadline(&self) -> Option<Instant> {
        if let Some(repair) = &self.repair {
            return repair.hard_deadline.into_iter().chain(repair.first_suspend.get().copied()).chain(self.session_end_deadline)
                .chain(self.pause.suspend.cleanup).min();
        }
        self.stop_deadline.map(|stop| {
            let normal = self.still_finalization_until.map_or(stop, |until| stop.max(until));
            self.session_end_deadline.map_or(normal, |hard| normal.min(hard))
        })
    }

    /// The session time now; none before the clock exists or when a sample fails.
    pub(super) fn now(&self) -> Option<SessionTimeUs> {
        self.bounds.origin.get().copied().and_then(|origin| origin.time(clock::qpc().ok()?).ok())
    }

    /// The UI status with the fields derived from the other facts.
    pub(super) fn status_view(&self) -> SessionStatus {
        let mut status = self.status.clone();
        let stopping = status.phase == SessionPhase::Stopping;
        let publishing = self.complete_publication == CompletePublication::Authorized;
        status.repairing = stopping && self.repair.is_some() && !publishing;
        status.pause_reasons = self.pause.reasons.iter().copied().collect();
        // Repair has no ordinary Stop limit. Authorization ends its UI phase.
        status.final_publication_pending = stopping && publishing
            && (self.repair.is_some() || self.finalization_deadline().is_some_and(|deadline| Instant::now() >= deadline));
        status
    }

    pub(super) fn receive_first_attempt(&mut self) {
        if self.reports.faults.attempt_failure().is_none()
            && let Some(report) = self.first_attempt.get().cloned() {
            let at = self.now();
            self.reports.faults.record(report, at);
        }
    }

    /// Record a fault in the controller's log. A lost activity becomes visible in the status at once.
    pub(super) fn record_fault(&mut self, report: FaultReport) {
        let first = report.class() == FaultClass::Attempt && self.first_attempt.get().is_none()
            && self.first_attempt.set(report.clone()).is_ok();
        self.receive_first_attempt();
        if first { return; }
        let now = self.now();
        if let Some(degraded) = self.reports.faults.record(report, now)
            && !self.status.degraded.contains(&degraded)
        {
            self.status.degraded.push(degraded);
        }
    }

    pub(super) fn send_health(&self, record: HealthRecord) -> bool {
        let pause = self.bounds.closed.filter(|_| self.status.phase == SessionPhase::Paused).map(|cut| cut.time);
        self.reports.context_health.as_ref().is_some_and(|sender| sender.try_send((record, pause)).is_ok())
    }

    /// A capture or video health condition for the context stream; dropped
    /// before the session clock exists, counted beyond the bound.
    pub(super) fn push_health(&mut self, kind: HealthKind, failure: Failure, monitor: Option<MonitorId>, ongoing: bool) {
        let Some(at) = self.now() else {
            crate::devlog::devlog!("health", "dropped before the session clock {kind:?} component={} operation={:?} native_code={} monitor={:?} ongoing={ongoing}", failure.component().label(), failure.operation(),
                crate::devlog::native_code(failure.native_code()), monitor.map(|monitor| monitor.0));
            return;
        };
        let health = HealthRecord { kind, failure, detected: at, first_affected: Some(at), ongoing, monitor, count: None };
        if !self.send_health(health) {
            crate::devlog::devlog!("health", "omitted from Context {kind:?} monitor={:?} detected_us={}",
                monitor.map(|monitor| monitor.0), at.0);
            self.reports.omitted_health = self.reports.omitted_health.saturating_add(1);
        }
    }
}


#[cfg(test)]
mod still_burst_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn still_progress_extends_only_publication_and_never_shutdown() {
        let stop = Instant::now();
        let mut facts = Facts::default();
        facts.stop_deadline = Some(stop);
        facts.segment_deadline = Some(stop);
        facts.still_finalization_until = Some(stop + Duration::from_secs(30));
        assert_eq!(facts.finalization_deadline(), facts.still_finalization_until);
        assert_eq!(facts.stop_deadline, Some(stop));
        assert_eq!(facts.segment_deadline, Some(stop));
        facts.session_end_deadline = Some(stop + Duration::from_secs(2));
        assert_eq!(facts.finalization_deadline(), facts.session_end_deadline);
    }
}

#[cfg(test)]
mod repair_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn publication_status_tracks_the_effective_deadline_and_replaces_repair() {
        let now = Instant::now();
        let mut facts = Facts::default();
        facts.status.phase = SessionPhase::Stopping;
        facts.stop_deadline = Some(now);
        facts.still_finalization_until = Some(now + Duration::from_secs(30));
        facts.complete_publication = CompletePublication::Authorized;
        assert!(!facts.status_view().final_publication_pending);
        facts.session_end_deadline = Some(now);
        assert!(facts.status_view().final_publication_pending);

        facts.session_end_deadline = None;
        facts.stop_deadline = facts.still_finalization_until;
        facts.repair = Some(Repair { first_suspend: Default::default(), hard_deadline: None, verified_revision: None });
        facts.complete_publication = CompletePublication::Awaiting;
        assert!(facts.status_view().repairing);
        assert!(!facts.status_view().final_publication_pending);
        facts.repair.as_mut().unwrap().verified_revision = Some(1);
        facts.complete_publication = CompletePublication::Authorized;
        let pending = facts.status_view();
        assert!(!pending.repairing && pending.final_publication_pending);
        for phase in [SessionPhase::Finished, SessionPhase::Failed] {
            facts.status.phase = phase;
            let terminal = facts.status_view();
            assert!(!terminal.repairing && !terminal.final_publication_pending);
        }
    }

    #[test]
    fn repair_ignores_only_the_ordinary_stop_deadline() {
        let now = Instant::now();
        let mut facts = Facts::default();
        facts.stop_deadline = Some(now);
        facts.repair = Some(Repair { first_suspend: Default::default(), hard_deadline: None, verified_revision: None });
        assert_eq!(facts.finalization_deadline(), None);
        facts.session_end_deadline = Some(now + Duration::from_secs(2));
        assert_eq!(facts.finalization_deadline(), facts.session_end_deadline);
        facts.repair.as_mut().unwrap().hard_deadline = Some(now + Duration::from_secs(1));
        assert_eq!(facts.finalization_deadline(), Some(now + Duration::from_secs(1)));
        facts.pause.suspend.cleanup = Some(now);
        assert_eq!(facts.finalization_deadline(), Some(now));
        assert!(facts.repair.unwrap().verified_revision.is_none());
    }
}
