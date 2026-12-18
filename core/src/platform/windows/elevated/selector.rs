use std::{
    num::NonZeroU64,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

use concurrent_queue::PopError;
use screen_fix_elevated::{Failure, READINESS, Result};
use screen_fix_native_observation::StaticLease;
use screen_fix_protocol::{
    AdmissionEpoch, AttemptId, GeometryId, QpcFrequency, QpcTick, SessionId,
    ipc::{EnvironmentChange, FocusAtReceipt, InputRegistration, ProducerGap, elevated::{
        ContextEvidence, HeldSnapshot, InputEvidence, Query, ReadBinding, VisitBinding, WindowInstance,
        runtime::{CoverageLoss, CoverageReason, EnvironmentRevision, IdentityClaim, Observation, Revocation, Status},
    }},
};

use crate::{
    config::ResolvedCaptureConfig,
    devlog::devlog,
    package::metadata::{SourceBlindInterval, SourceBlindReason},
    platform::windows::controller::{SourceChange, SourcePreparation, VisitCoverage, WorkerSession},
    session::{AdmissionBoundary, SourceStage, SourceStatus},
    util::keep_earlier,
};

use super::{
    CLEANUP, LaunchStatus, Ticket, WORK_PER_POLL,
    context_queue::{ContextDelivery, ContextQueue},
    ingress::{Ingress, InputCertificate, InputStagingLoss},
    peer::{Peer, Progress},
    visit::{Change, Host, Recovered, add_time, matches_target},
};
use super::super::{clock, context::{ACCESS_RECHECK, Context, FramePolicy, Invalidation, identity::WindowProcess}, display::topology::BufferTopology,
    pipeline::{InputOpening, InputPrefix, channel::{self, Delivery}},
    preflight::{Foreground, ForegroundApproval, classify_expected_foreground}};

static CLASSIFIER_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(in crate::platform::windows) struct ClosingHost {
    host: Host,
    active: Option<VisitBinding>,
    cutoff: QpcTick,
    deadline: Instant,
    closed: bool,
    stopped: bool,
}

pub(in crate::platform::windows) struct Selector<'a> {
    attempt: AttemptId,
    session: SessionId,
    frequency: QpcFrequency,
    frames: &'a FramePolicy,
    session_status: &'a WorkerSession,
    pub(in crate::platform::windows) coverage: VisitCoverage,
    blind: Option<(AdmissionEpoch, QpcTick, SourceBlindReason)>,
    change: Option<SourceChange>,
    certified_epoch: Option<AdmissionEpoch>,
    pub(in crate::platform::windows) retired_ordinary: Option<AdmissionEpoch>,
    classifier: Classifier,
    ticket: Option<Ticket>,
    host: Option<Host>,
    launched: bool,
    withdrawn_dispatch: bool,
    pending: Option<Pending>,
    opened: Option<OpenVisit>,
    ingress: Option<Ingress>,
    queue: ContextQueue,
    interrupted: Option<QpcTick>,
    closed_before: Option<QpcTick>,
    focus_deadline: Option<Instant>,
    loss: Option<CoverageLossReport>,
    recovered: Option<Recovered>,
    environment_sequence: u64,
    geometry_revision: Option<u64>,
    stopping: bool,
    stage: SourceStage,
    helper_check: Option<HelperCheck>,
    /// The suspend count at the last tick that found the attached collector
    /// live (E4). A larger count means the system slept since.
    power: super::super::controller::PowerState,
    live_suspends: u64,
    controller_progress: QpcTick,
    /// The collector was lost across a system sleep. It is not relaunched in
    /// this attempt (A2, A5): elevated foregrounds stay with the standard
    /// source and are suppressed (E4).
    collector_lost: bool,
}

/// The coverage an open visit lost when its input closed for a resync (E3).
#[derive(Clone, Copy)]
pub(in crate::platform::windows) struct CoverageLossReport {
    pub(in crate::platform::windows) binding: VisitBinding,
    /// The first receipt the visit no longer covers.
    pub(in crate::platform::windows) before: QpcTick,
    pub(in crate::platform::windows) cause: CoverageReason,
    pub(in crate::platform::windows) gap: Option<ProducerGap>,
}

/// A standard-helper registration check requested before returning to the
/// standard source (E4).
#[derive(Clone, Copy)]
struct HelperCheck {
    /// The preparation epoch of the switch.
    epoch: AdmissionEpoch,
    /// The suspend sequence at the request; a sleep restarts the check.
    suspends: u64,
    requested: QpcTick,
    until: Instant,
}

struct Pending {
    epoch: AdmissionEpoch,
    approval: ForegroundApproval,
    until: Instant,
}

impl Pending {
    fn withdraw(slot: &mut Option<Self>, epoch: AdmissionEpoch, started: bool) -> bool {
        started && slot.take_if(|candidate| candidate.epoch == epoch).is_some()
    }
}

#[derive(Clone, Copy)]
pub(in crate::platform::windows) struct OpenVisit {
    pub(in crate::platform::windows) binding: VisitBinding,
    pub(in crate::platform::windows) completed: QpcTick,
    pub(in crate::platform::windows) held: Option<HeldSnapshot>,
    pub(in crate::platform::windows) focus: FocusAtReceipt,
    pub(in crate::platform::windows) coverage: CoverageLoss,
    pub(in crate::platform::windows) registration: InputRegistration,
}

impl<'a> Selector<'a> {
    pub(in crate::platform::windows) fn new(
        attempt: AttemptId, session: SessionId, frequency: QpcFrequency,
        config: &ResolvedCaptureConfig, frames: &'a FramePolicy, session_status: &'a WorkerSession,
    ) -> Result<Self> {
        Ok(Self {
            attempt, session, frequency, frames, session_status, coverage: VisitCoverage::default(), blind: None, change: None, certified_epoch: None, retired_ordinary: None, classifier: Classifier::start(config)?,
            ticket: None, host: None, launched: false, withdrawn_dispatch: false, pending: None,
            opened: None, ingress: None, queue: ContextQueue::default(), interrupted: None,
            closed_before: None, focus_deadline: None, loss: None, recovered: None,
            environment_sequence: 0, geometry_revision: None, stopping: false, stage: SourceStage::Foreground,
            helper_check: None, power: Default::default(), live_suspends: 0, controller_progress: QpcTick(0), collector_lost: false,
        })
    }

    pub(in crate::platform::windows) fn tick(
        &mut self, topology: &BufferTopology,
        active: Option<InputOpening>, changes: u32, ordinary: Option<QpcTick>, boundaries: &mut InputPrefix,
        context: &mut Context<'_>,
    ) -> Result<()> {
        let session = self.session_status;
        if let Some(change) = boundaries.take_source_change() {
            self.change = Some(change);
        }
        let result = self.service(topology, active, changes, ordinary, boundaries, context);
        let Some(host) = self.host.as_ref() else { return result; };
        if host.live() {
            if result.is_ok() { self.mark_live(); }
            return result;
        }
        // E4: a collector lost across a system sleep is G, not a source
        // failure. Its lease, watchdogs and suspend cleanup bound run on QPC,
        // which includes the sleep. It needs a suspend after the host was
        // last live, and no elevated epoch open. There is no relaunch. The
        // suspend count needs no resume mark, which may not be recorded yet
        // when the dead peer is seen (D3).
        let slept = session.power().selector.receive(&mut self.power).sequence > self.live_suspends;
        if result.is_err() && slept && active.is_none_or(|open| !open.elevated) {
            self.host = None;
            self.pending = None;
            self.collector_lost = true;
            self.stage = SourceStage::Foreground;
            session.report_health(crate::package::outcome::HealthKind::ElevatedSourceSleep,
                crate::package::diagnostics::Failure::new(crate::package::diagnostics::FailureComponent::ElevatedSource,
                    "Keep the elevated collector across a system sleep", None), None, false, Some(boundaries));
            return Ok(());
        }
        result
    }

    fn service(
        &mut self, topology: &BufferTopology,
        active: Option<InputOpening>, mut changes: u32, ordinary: Option<QpcTick>, boundaries: &mut InputPrefix,
        context: &mut Context<'_>,
    ) -> Result<()> {
        let session = self.session_status;
        let observed = clock::qpc().map_err(|_| Failure::Supervisor)?;
        if self.stopping || session.closing() {
            // The lease stays renewed until `begin_stop` sends the terminal command (E4).
            // A failed renewal surfaces as the actual Stop outcome there.
            let progress = self.progress(observed)?;
            if let Some(host) = self.host.as_mut() { let _ = host.renew_lease(progress); }
            return Ok(());
        }
        self.withdraw_unauthorized(observed, boundaries)?;
        let foreground = self.classifier.poll()?;
        let classified_failure = match foreground {
            Some(Foreground::Unknown(error)) => error.source_failure(),
            _ => None,
        };
        let elevated = foreground.is_some_and(Foreground::is_elevated);
        // D-8 A: only a failure of the current grant's required access fails
        // the source; any other unclassifiable foreground stays suppressed.
        if let Some(failure) = classified_failure
            && let Some(visit) = self.host.as_ref().and_then(Host::binding)
            && self.classifier.current.as_ref().is_some_and(|(proof, _)| WindowInstance::from(*proof) == visit.foreground)
            && session.started() && self.authorized(boundaries, visit.epoch)
        {
            if session.fail_classified_source(failure) {
                context.discard_elevated_clipboard(None);
                self.frames.clear();
                self.cancel();
            }
            return Ok(());
        }
        if self.geometry_revision.is_some_and(|revision| topology.revision() != revision) {
            changes |= EnvironmentChange::Display.bit();
            self.geometry_revision = None;
        }
        if let Some(open) = active {
            if open.elevated {
                let host = self.host.as_mut().ok_or(Failure::Protocol)?;
                if !host.foreground_current() || changes != 0 {
                    context.discard_elevated_clipboard(None);
                    self.stage = SourceStage::Cleanup;
                    self.interrupt(observed);
                    self.require_source_change(open.boundary.epoch);
                    if changes == 0 {
                        self.host.as_mut().ok_or(Failure::Protocol)?.revoke(observed)?;
                    }
                }
            } else if elevated && !self.collector_lost {
                self.retired_ordinary = Some(open.boundary.epoch);
                // Revoke the old epoch before clear advances the policy revision.
                // A fresh observation must not restore it during handoff.
                self.require_source_change(open.boundary.epoch);
                self.frames.clear();
            }
        }
        if changes != 0 && let Some(host) = self.host.as_mut() {
            let limits = session.capture_drain_limits(boundaries.latest_limits());
            let limit = limits.segment.into_iter().chain(limits.forced).min();
            let cleanup = limit.map(|limit| add_time(observed, self.frequency, limit.saturating_duration_since(Instant::now())))
                .transpose()?;
            Self::environment(host, &mut self.environment_sequence, changes, observed, cleanup)?;
        }
        self.poll_launch(boundaries)?;
        self.poll_host(active.map(|open| open.boundary), context)?;
        let preparation = if active.is_none() {
            let pending = boundaries.source_preparation();
            if let Some(change) = boundaries.take_source_change() { self.change = Some(change); }
            pending.filter(|phase|
                self.change.as_ref().is_some_and(|change| change.live(phase.epoch)))
        } else { None };
        if active.is_none() && self.host.as_ref().is_some_and(|host| self.pending.as_ref().is_some_and(|pending| {
            Instant::now() >= pending.until && (!host.configured()
                || preparation.as_ref().is_some_and(|phase| phase.epoch == pending.epoch))
        }))
        {
            return Err(Failure::ReadinessDeadline);
        }
        if self.focus_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Failure::Witness);
        }
        let progress = self.progress(observed)?;
        if let Some(active) = active {
            if active.elevated && self.change.as_ref().is_some_and(|change| change.live(active.boundary.epoch)) {
                let host = self.host.as_mut().ok_or(Failure::Protocol)?;
                if !host.awaiting_close() && host.binding().is_some() {
                    if host.activating() {
                        self.stage = SourceStage::Activation;
                        host.activate(active.boundary.epoch, active.boundary.qpc, progress)?;
                    } else {
                        host.refresh_focus(progress)?;
                        if !self.recovered.is_some_and(|read| Some(read.binding) == host.binding()) {
                            host.retry_held(progress.now)?;
                        }
                    }
                }
            }
        } else if let Some(phase) = preparation {
            self.prepare(topology, &phase, progress, ordinary, boundaries)?;
        }
        if let Some(host) = self.host.as_mut() {
            host.maintain(progress)?;
            // A stale held read or local proof may have revoked the grant
            // without a separate Invalidated status. Closed can also have
            // removed the binding in this same poll.
            if let Some(open) = active.filter(|open| open.elevated)
                && (host.awaiting_close() || host.binding().is_none())
            {
                self.require_source_change(open.boundary.epoch);
            }
        }
        Ok(())
    }

    pub(in crate::platform::windows) fn require_source_change(&mut self, epoch: AdmissionEpoch) {
        SourceChange::request_once(&mut self.change, self.session_status, epoch);
    }

    fn abandon_preparation(&mut self, epoch: AdmissionEpoch) {
        if !Pending::withdraw(&mut self.pending, epoch, self.session_status.started()) { return; }
        self.require_source_change(epoch);
        self.classifier.invalidate();
    }

    pub(in crate::platform::windows) fn close(&mut self, cutoff: QpcTick) -> Result<()> {
        if self.host.as_ref().and_then(Host::binding).is_some() {
            self.stage = SourceStage::Cleanup;
        }
        self.interrupt(cutoff);
        if let Some(host) = self.host.as_mut() {
            host.revoke(cutoff)?;
        }
        Ok(())
    }

    pub(in crate::platform::windows) fn stage(&self) -> SourceStage { self.stage }

    pub(in crate::platform::windows) fn open_visit(&self) -> Option<OpenVisit> { self.opened }

    pub(in crate::platform::windows) fn awaiting_close(&self) -> bool {
        self.host.as_ref().is_some_and(Host::awaiting_close)
    }

    pub(in crate::platform::windows) fn closing_received(&self, cutoff: QpcTick) -> bool {
        self.ingress.as_ref().is_none_or(|ingress| {
            ingress.received_through(self.closed_before.map_or(cutoff, |before| before.min(cutoff)))
        })
    }

    pub(in crate::platform::windows) fn media_open(&self) -> bool {
        self.opened.is_some() && self.ingress.as_ref().is_some_and(Ingress::media_open)
    }

    pub(in crate::platform::windows) fn note_blind(
        &mut self, epoch: AdmissionEpoch, start: QpcTick, reason: SourceBlindReason,
    ) {
        if self.blind.is_none_or(|(old_epoch, old, _)| old_epoch != epoch || start < old) {
            self.blind = Some((epoch, start, reason));
        }
    }

    pub(in crate::platform::windows) fn finish_blind(
        &mut self, boundary: AdmissionBoundary, clock: crate::protocol::ClockOrigin, before: QpcTick,
    ) {
        if let Some((epoch, start, reason)) = self.blind.take()
            && epoch == boundary.epoch
            && let (Ok(start_t_us), Ok(before_t_us)) = (clock.time(start.max(boundary.qpc)), clock.time(before))
        {
            self.session_status.record_source_blind(SourceBlindInterval { epoch, start_t_us, before_t_us, reason });
        }
    }

    pub(in crate::platform::windows) fn note_opening(&mut self, boundary: AdmissionBoundary, visit: OpenVisit) {
        let start = if self.certified_epoch == Some(boundary.epoch) { visit.coverage.first_qpc } else { boundary.qpc };
        self.note_blind(boundary.epoch, start, SourceBlindReason::ElevatedOpening(visit.coverage.reason));
    }

    pub(in crate::platform::windows) fn certified_capture(&mut self, epoch: AdmissionEpoch) {
        self.certified_epoch = Some(epoch);
        self.stage = SourceStage::Capture;
    }

    pub(in crate::platform::windows) fn current_visit(&self) -> bool {
        self.host.as_ref().is_some_and(Host::current)
    }

    pub(in crate::platform::windows) fn certified_before(&self) -> Option<QpcTick> {
        self.input_certificate(None).map(|certificate| certificate.before)
    }

    pub(in crate::platform::windows) fn input_certificate(&self, cutoff: Option<QpcTick>) -> Option<InputCertificate> {
        self.ingress.as_ref()?.certificate(self.input_cutoff(cutoff))
    }

    pub(in crate::platform::windows) fn registration_before(&self, visit: VisitBinding) -> Option<QpcTick> {
        self.ingress.as_ref().filter(|i| i.visit() == visit)?.registration_before(self.input_cutoff(None))
    }

    fn input_cutoff(&self, cutoff: Option<QpcTick>) -> Option<QpcTick> {
        let cutoff = match (cutoff, self.closed_before) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        };
        // A native notice can sit behind an optional completion in receipt
        // order. An unmaterialized notice reserves its conservative source
        // interval even if a later lane watermark already covers it.
        self.queue.earliest_notice().map_or(cutoff,
            |first| Some(cutoff.map_or(first, |bound| bound.min(first))))
    }

    pub(in crate::platform::windows) fn context_before(&self) -> Option<QpcTick> {
        let before = self.ingress.as_ref()?.context_before()?;
        Some(self.closed_before.map_or(before, |cut| before.min(cut)))
    }

    pub(in crate::platform::windows) fn read_deadline(&self, at: QpcTick, budget: Duration) -> Result<QpcTick> {
        add_time(at, self.frequency, budget)
    }

    pub(in crate::platform::windows) fn query(
        &mut self, binding: ReadBinding, build: impl FnOnce(ReadBinding) -> Query, secondary: Option<IdentityClaim>,
    ) -> Result<Option<ReadBinding>> {
        if self.opened.is_none_or(|opened| opened.binding != binding.visit) || !self.current_visit() {
            return Ok(None);
        }
        let Some(host) = &mut self.host else { return Ok(None); };
        host.optional_read(binding, build, secondary)
    }

    pub(in crate::platform::windows) fn deferred_read(&self, expected: ReadBinding) -> bool {
        self.queue.deferred_read(expected)
    }

    /// The staged context deliveries ready at `at` (`ContextQueue::ready`).
    pub(in crate::platform::windows) fn observations(&mut self, at: QpcTick) -> Vec<(QpcTick, ContextDelivery)> {
        let before = self.context_before();
        self.queue.ready(before, at)
    }

    pub(in crate::platform::windows) fn take_input(&mut self, visit: VisitBinding, before: QpcTick, accept: impl FnMut(InputEvidence)) {
        if let Some(ingress) = &mut self.ingress {
            ingress.take(visit, before, accept);
        }
    }

    pub(in crate::platform::windows) fn confirm_input(&mut self, certificate: InputCertificate) {
        if let Some(ingress) = &mut self.ingress {
            ingress.confirm(certificate);
        }
    }

    pub(in crate::platform::windows) fn take_interruption(&mut self) -> Option<QpcTick> { self.interrupted.take() }

    pub(in crate::platform::windows) fn take_loss(&mut self) -> Option<CoverageLossReport> {
        self.loss.take()
    }

    pub(in crate::platform::windows) fn take_staging_loss(&mut self) -> Option<InputStagingLoss> {
        self.ingress.as_mut().and_then(Ingress::take_pressure)
    }

    /// Native gaps of the previous binding delivered before the resync sample (E3).
    pub(in crate::platform::windows) fn take_prior_gaps(&mut self) -> Vec<ProducerGap> {
        self.ingress.as_mut().map(|ingress| ingress.take_prior().collect()).unwrap_or_default()
    }

    pub(in crate::platform::windows) fn require_held(&mut self, visit: VisitBinding, now: QpcTick) {
        if let Some(host) = self.host.as_mut().filter(|host| host.binding() == Some(visit)) {
            host.require_held(now);
        }
    }

    pub(in crate::platform::windows) fn take_recovered(&mut self) -> Option<Recovered> {
        let read = self.recovered.take()?;
        self.ingress.as_ref()?.can_synchronize(read.binding, read.completed).then_some(read)
    }

    pub(in crate::platform::windows) fn held_installed(&mut self, visit: VisitBinding) {
        if let Some(host) = self.host.as_mut().filter(|host| host.binding() == Some(visit)) {
            host.recovered();
        }
    }

    // Loss of Host::current can also mean witness or desktop loss.
    pub(in crate::platform::windows) fn observe_visit_loss(&mut self, before: QpcTick) {
        self.interrupt(before);
        self.focus_deadline.get_or_insert(Instant::now() + READINESS);
    }

    pub(in crate::platform::windows) fn observe_focus_loss(&mut self, before: QpcTick) {
        self.interrupt_scope(before, true);
        self.focus_deadline.get_or_insert(Instant::now() + READINESS);
    }

    pub(in crate::platform::windows) fn switching(&self) -> bool {
        self.pending.is_some() || self.ticket.is_some()
    }

    /// E1: a pending or unknown classification is not inactivity. The
    /// standard source stays selected until the selector decides that the
    /// collector is required, which also latches the source change; approval
    /// is decided per receipt by the gate.
    pub(in crate::platform::windows) fn ordinary_allowed(&self) -> bool {
        !self.stopping && !self.collector_required()
    }

    // Current classification only. The epoch latch survives a foreground return.
    fn collector_required(&self) -> bool {
        !self.stopping && !self.collector_lost && self.classifier.current.as_ref().is_some_and(|(_, value)| value.is_elevated())
    }

    /// Records of an interrupted visit past its certified prefix (E1). They
    /// never reach the Receiver; the caller counts them.
    pub(in crate::platform::windows) fn take_uncertified(&mut self, visit: VisitBinding, lost: impl FnMut(InputEvidence)) {
        if let Some(ingress) = self.ingress.as_mut().filter(|ingress| ingress.visit() == visit) {
            ingress.drain().for_each(lost);
        }
    }

    pub(in crate::platform::windows) fn cancel_before(&mut self, visit: VisitBinding, cutoff: QpcTick) {
        restrict_visit(self.frames, self.session_status, &self.coverage, visit, cutoff);
        if self.ingress.as_ref().is_some_and(|ingress| ingress.visit() == visit) {
            self.interrupt(cutoff);
        }
        self.cancel();
    }

    pub(in crate::platform::windows) fn cancel(&mut self) {
        if let Some(ingress) = &self.ingress {
            let before = self.input_certificate(None).map_or_else(|| ingress.opening(), |certificate| certificate.before);
            self.interrupt(before);
        }
        self.stopping = true;
        self.ticket.take();
        // The host stays attached: `begin_stop` sends the terminal command and waits
        // for the terminal acknowledgement within the cleanup bound (E4).
        self.opened = None;
        self.retire_queue();
        self.focus_deadline = None;
        self.recovered = None;
    }

    pub(in crate::platform::windows) fn begin_stop(&mut self, cutoff: QpcTick, limit: Option<Instant>) -> Result<Option<ClosingHost>> {
        self.stopping = true;
        self.ticket.take();
        self.interrupt(cutoff);
        let Some(mut host) = self.host.take() else { return Ok(None); };
        let active = host.binding();
        let deadline = limit.map_or_else(|| Instant::now() + CLEANUP, |stop| (Instant::now() + CLEANUP).min(stop));
        let now = clock::qpc().map_err(|_| Failure::Supervisor)?;
        let cleanup_deadline_qpc = add_time(now, self.frequency, deadline.saturating_duration_since(Instant::now()))?;
        // Both terminal commands require Closed for a bound visit, then Stopped.
        // Keep the earlier admission cutoff for the local data drain.
        if let Some(ended) = self.session_status.session_end_qpc(cutoff) {
            Self::environment(&mut host, &mut self.environment_sequence, EnvironmentChange::SessionEnding.bit(),
                ended.min(now), Some(cleanup_deadline_qpc))?;
        } else {
            host.send_stop(cutoff.min(now), cleanup_deadline_qpc)?;
        }
        Ok(Some(ClosingHost { host, active, cutoff, deadline, closed: active.is_none(), stopped: false }))
    }

    pub(in crate::platform::windows) fn poll_stop(&mut self, closing: &mut ClosingHost) -> Result<bool> {
        let session = self.session_status;
        let frames = self.frames;
        for _ in 0..WORK_PER_POLL {
            if closing.stopped { break; }
            let status = closing.host.next_status()?;
            if let Some(status) = &status {
                let now = clock::qpc().map_err(|_| Failure::Supervisor)?;
                if matches!(status, Status::Invalidated { before_qpc, .. } | Status::Closed { before_qpc, .. }
                    if *before_qpc > now)
                {
                    return Err(Failure::Protocol);
                }
                apply_status_restriction(status, now, self.ingress.as_ref(), &mut self.closed_before,
                    |visit, before| restrict_scope(frames, session, &self.coverage, visit, before, focus_only(status)));
                if let Some(report) = closing_resync(status, now, self.ingress.as_ref().map(Ingress::visit)) {
                    self.loss = Some(report);
                }
            }
            match status {
                Some(Status::Stopped) => {
                    if !closing.closed { return Err(Failure::Protocol); }
                    session.update_elevated_evidence(|evidence| evidence.stopped = true);
                    closing.stopped = true;
                }
                Some(Status::Invalidated { visit, reason, .. })
                    if matches!(reason, Revocation::LateNotice | Revocation::WitnessLost)
                        && closing.host.historical(visit) =>
                {
                    if let Some(failure) = revocation_failure(reason) {
                        session.source_finalization_failed(failure);
                    }
                }
                Some(Status::Closed { visit, before_qpc })
                    if closing.active.is_some_and(|active| same_grant(active, visit)) =>
                {
                    keep_earlier(&mut self.closed_before, before_qpc);
                    closing.closed = true;
                }
                Some(Status::Invalidated { visit, before_qpc, reason })
                    if closing.active.is_some_and(|active| same_grant(active, visit)) =>
                {
                    keep_earlier(&mut self.closed_before, before_qpc);
                    if let Some(failure) = revocation_failure(reason) {
                        session.source_finalization_failed(failure);
                    }
                }
                Some(Status::Configured) => session.update_elevated_evidence(|evidence| evidence.configured = true),
                Some(Status::Failed(failure)) => return Err(Failure::NativeProducer(failure)),
                Some(_) => {}
                None => break,
            }
        }
        if Instant::now() >= closing.deadline {
            // A terminal control record confirms host cleanup. The
            // received certificates still bound the independently read data.
            return if closing.stopped { Ok(true) } else { Err(Failure::CleanupDeadline) };
        }
        let peer_exited = drain_closed_lanes(&mut closing.host, &mut self.ingress, &mut self.closed_before,
            self.frames, self.session_status, &self.coverage, closing.stopped)?;
        if closing.stopped && (peer_exited || self.closing_received(closing.cutoff)) { return Ok(true); }
        Ok(false)
    }

    fn prepare(
        &mut self, topology: &BufferTopology, phase: &SourcePreparation,
        progress: Progress, ordinary: Option<QpcTick>, boundaries: &mut InputPrefix,
    ) -> Result<()> {
        let session = self.session_status;
        if self.ticket.is_some() { return Ok(()); }
        let ready = self.host.as_mut().map(|host| host.armed(progress.now)).transpose()?.flatten();
        if let (Some((registration, focus)), Some(pending)) = (ready, &self.pending) {
            if !required_registration(registration, session.config().profile().pen_hid()) {
                return Err(Failure::RequiredRegistration);
            }
            session.source_ready(pending.epoch, pending.approval.clone(), Some(focus));
            return Ok(());
        }
        if self.host.as_ref().and_then(Host::binding).is_some() { return Ok(()); }
        if let Some(pending) = &mut self.pending && pending.epoch != phase.epoch {
            match self.host.as_ref() {
                Some(host) if host.configured() && phase.startup.is_some() => {
                    // Startup still needs the foreground identified before consent.
                    pending.epoch = phase.epoch;
                    pending.until = Instant::now() + READINESS;
                }
                // The consent/configuration phase is over. A new live
                // preparation independently selects the current foreground.
                Some(host) if host.configured() => self.pending = None,
                Some(_) => return Ok(()),
                None => self.pending = None,
            }
        }
        if self.pending.is_none() {
            let Some(approval) = phase.startup.as_ref().or_else(|| {
                match self.classifier.current.as_ref().map(|(_, classification)| classification) {
                    Some(Foreground::Approved(approval)) => Some(approval),
                    _ => None,
                }
            }).cloned() else { return Ok(()); };
            // A lost collector is not relaunched (E4); this candidate waits.
            if approval.elevated().is_some() && self.collector_lost { return Ok(()); }
            if approval.elevated().is_none() {
                let Some(checked) = ordinary else {
                    self.stage = SourceStage::Readiness;
                    return Err(Failure::StandardHelperUnavailable);
                };
                // Returning from the collector needs a registration check of
                // the standard helper newer than this switch request (E4).
                if self.host.is_some() {
                    // The request belongs to this switch; a sleep restarts it.
                    let suspends = session.power().selector.receive(&mut self.power).sequence;
                    let current = self.helper_check.filter(|check| check.epoch == phase.epoch && check.suspends == suspends);
                    let check = match current {
                        Some(check) => check,
                        None => {
                            session.request_input_check();
                            *self.helper_check.insert(HelperCheck {
                                epoch: phase.epoch, suspends, requested: progress.now, until: Instant::now() + READINESS,
                            })
                        }
                    };
                    if checked <= check.requested {
                        if Instant::now() < check.until { return Ok(()); }
                        self.stage = SourceStage::Readiness;
                        return Err(Failure::StandardHelperUnavailable);
                    }
                }
                self.helper_check = None;
                session.source_ready(phase.epoch, approval, None);
                return Ok(());
            }
            self.pending = Some(Pending { epoch: phase.epoch, approval, until: Instant::now() + READINESS });
        }
        self.stage = SourceStage::Readiness;
        session.source_pending(phase.epoch, SourceStatus::AwaitingReadiness);
        let pending = self.pending.as_ref().ok_or(Failure::Protocol)?;
        let claim = pending.approval.elevated().ok_or(Failure::Protocol)?;
        if Instant::now() >= pending.until {
            return Err(Failure::ReadinessDeadline);
        }
        if !matches_target(claim)? {
            self.abandon_preparation(phase.epoch);
            return Ok(());
        }
        let authorization = session.source_dispatch(phase, claim);
        if let Some(host) = self.host.as_mut() {
            let revision = topology.revision();
            if let Some(geometry) = geometry(topology, session, pending.approval.window())
                && topology.revision() == revision
            {
                match host.prepare(&authorization, geometry, progress, pending.until) {
                    Ok(true) => self.geometry_revision = Some(revision),
                    Ok(false) => {}
                    Err(Failure::TargetChanged) => self.abandon_preparation(phase.epoch),
                    Err(Failure::Cancelled) if session.closing() || !phase.current() || !boundaries.authorizes_collector(phase.epoch) => {}
                    Err(failure) => return Err(failure),
                }
            }
        } else if !self.launched {
            if session.closing() || boundaries.source_preparation().is_none_or(|pending| pending.epoch != phase.epoch) {
                return Ok(());
            }
            self.stage = SourceStage::Consent;
            session.update_elevated_evidence(|evidence| evidence.requested = true);
            let ticket = match Ticket::start(self.attempt.clone(), self.session.clone(), authorization) {
                Ok(ticket) => ticket,
                Err(Failure::Busy) if self.withdrawn_dispatch => {
                    self.stage = SourceStage::Readiness;
                    return Ok(());
                }
                Err(failure) => return Err(failure),
            };
            session.source_pending(phase.epoch, SourceStatus::AwaitingConsent);
            self.ticket = Some(ticket);
            self.launched = true;
            self.withdrawn_dispatch = false;
        } else {
            return Err(Failure::Transport);
        }
        Ok(())
    }

    fn poll_launch(&mut self, boundaries: &mut InputPrefix) -> Result<()> {
        let result = self.poll_launch_once(boundaries);
        if let Err(failure) = &result {
            devlog!("elevated", "launch failed stage={:?} failure={failure:?}", self.stage);
        }
        result
    }

    fn poll_launch_once(&mut self, boundaries: &mut InputPrefix) -> Result<()> {
        let session = self.session_status;
        let Some(ticket) = self.ticket.as_mut() else { return Ok(()); };
        let epoch = self.pending.as_ref().ok_or(Failure::Protocol)?.epoch;
        match ticket.poll() {
            LaunchStatus::AwaitingConsent => {}
            LaunchStatus::Authenticating => {
                if self.stage != SourceStage::Readiness {
                    devlog!("elevated", "consent returned epoch={}: authenticating the collector", epoch.0);
                }
                self.stage = SourceStage::Readiness;
                session.source_pending(epoch, SourceStatus::AwaitingReadiness);
            }
            LaunchStatus::Complete { authenticating, result } => {
                if authenticating {
                    self.stage = SourceStage::Readiness;
                }
                let dispatched = ticket.was_dispatched();
                devlog!("elevated", "launch complete epoch={} authenticating={authenticating} dispatched={dispatched} result={:?}",
                    epoch.0, result.as_ref().map(|_| "authenticated"));
                self.ticket.take();
                // The shell call returned when binding began or consent failed (E4).
                let returned = authenticating || matches!(&result, Err(Failure::ConsentDenied | Failure::ConsentLaunch));
                session.update_elevated_evidence(|evidence| {
                    evidence.consent_dispatched |= dispatched;
                    evidence.consent_returned |= returned;
                });
                if !dispatched && matches!(&result, Err(Failure::TargetChanged)) {
                    self.abandon_preparation(epoch);
                    self.withdraw_launch(true);
                    return Ok(());
                }
                if matches!(&result, Err(Failure::Cancelled)) && !dispatched
                    && !self.authorized(boundaries, epoch)
                {
                    self.withdraw_launch(false);
                    return Ok(());
                }
                let (authenticated, until) = result?;
                session.update_elevated_evidence(|evidence| evidence.authenticated = true);
                if session.closing() { return Ok(()); }
                let pending = self.pending.as_mut().ok_or(Failure::Protocol)?;
                pending.until = until;
                self.host = Some(Host::new(Peer::start(authenticated, &self.attempt, &self.session, self.frequency,
                    session.config().profile(), until)?, self.frequency)?);
                self.mark_live();
                devlog!("elevated", "collector ready epoch={}", epoch.0);
                session.source_pending(epoch, SourceStatus::AwaitingReadiness);
            }
        }
        Ok(())
    }

    pub(in crate::platform::windows) fn elevated_proof(
        &self, boundaries: &mut InputPrefix, epoch: AdmissionEpoch,
    ) -> Option<super::super::controller::ActiveSourceProof> {
        if !self.source_active(boundaries, epoch, true) { return None; }
        Some(self.session_status.elevated_proof(self.change.as_ref()?))
    }

    pub(in crate::platform::windows) fn source_active(
        &self, boundaries: &mut InputPrefix, epoch: AdmissionEpoch, elevated: bool,
    ) -> bool {
        self.change.as_ref().is_some_and(|change| change.live(epoch))
            && boundaries.source_active(epoch, elevated) && !self.session_status.closing()
    }

    fn authorized(&self, boundaries: &mut InputPrefix, epoch: AdmissionEpoch) -> bool {
        !self.session_status.closing() && self.change.as_ref().is_some_and(|change| change.live(epoch))
            && boundaries.authorizes_collector(epoch)
    }

    fn withdraw_unauthorized(&mut self, observed: QpcTick, boundaries: &mut InputPrefix) -> Result<()> {
        if let Some(visit) = self.host.as_ref().and_then(Host::binding)
            && !self.authorized(boundaries, visit.epoch) {
            let before = boundaries.withdrawal_cutoff(visit.epoch, observed);
            self.close(before)?;
        }
        if self.ticket.is_some() && self.pending.as_ref().is_some_and(|pending| !self.authorized(boundaries, pending.epoch))
            && self.ticket.as_ref().is_some_and(Ticket::withdraw_undispatched)
        {
            self.ticket.take();
            self.withdraw_launch(false);
        }
        Ok(())
    }

    /// Drop a launch that was withdrawn before its consent dispatch.
    fn withdraw_launch(&mut self, target_changed: bool) {
        if !target_changed { self.pending = None; }
        self.launched = false;
        self.withdrawn_dispatch = true;
        self.session_status.update_elevated_evidence(|evidence| evidence.withdrawn_launches = evidence.withdrawn_launches.saturating_add(1));
    }

    fn poll_host(&mut self, active: Option<AdmissionBoundary>, context: &mut Context<'_>) -> Result<()> {
        if self.host.is_none() { return Ok(()); }
        self.poll_status(active, context)?;
        self.poll_observations()?;
        self.poll_input(active)?;
        self.revoke_on_pressure(context)
    }

    /// Apply up to `WORK_PER_POLL` collector statuses.
    fn poll_status(&mut self, active: Option<AdmissionBoundary>, context: &mut Context<'_>) -> Result<()> {
        let (frames, session) = (self.frames, self.session_status);
        for _ in 0..WORK_PER_POLL {
            let Some(host) = self.host.as_mut() else { break; };
            let Some(status) = host.next_status()? else { break; };
            let now = clock::qpc().map_err(|_| Failure::Supervisor)?;
            let restrict = |visit, before| restrict_scope(frames, session, &self.coverage, visit, before, focus_only(&status));
            apply_status_restriction(&status, now, self.ingress.as_ref(), &mut self.closed_before, restrict);
            // Closing grants revoke the replacement directly, without an InputClosed change.
            if host.awaiting_close()
                && let Some(report) = closing_resync(&status, now, self.ingress.as_ref().map(Ingress::visit))
            {
                self.loss = Some(report);
            }
            let change = host.status(status, now)?;
            self.apply_change(change, active, now, context)?;
        }
        Ok(())
    }

    /// Apply the grant change of one collector status, applied at `now`.
    fn apply_change(&mut self, change: Change, active: Option<AdmissionBoundary>, now: QpcTick, context: &mut Context<'_>) -> Result<()> {
        // Keep the collector's reason and original cutoff before the statuses
        // merge into the earliest interruption for the input prefix.
        let mut withdraw = |binding, cause| {
            if context.visit().and_then(|visit| visit.elevated_binding()) == Some(binding) {
                context.discard_elevated_clipboard(cause);
            }
        };
        let session = self.session_status;
        if crate::devlog::ENABLED {
            log_change(&change);
        }
        match change {
            Change::None => {}
            Change::Configured => session.update_elevated_evidence(|evidence| evidence.configured = true),
            Change::Registered { binding, at, registration, held } => {
                session.elevated_registration(binding.epoch, at, registration, held);
            }
            Change::ReadRejected { read, reason } => {
                if self.opened.is_some_and(|opened| opened.binding == read.visit) {
                    self.queue.push(now, ContextDelivery::Rejected(read, reason));
                }
            }
            Change::InputOpened { binding, focus, completed, snapshot, coverage, registration } => {
                self.queue.reopen(binding);
                self.opened = Some(OpenVisit { binding, completed, held: snapshot, focus, coverage, registration });
                self.ingress = Some(Ingress::new(binding, focus, completed, coverage.before_qpc));
                self.closed_before = None;
                self.focus_deadline = None;
                self.pending = None;
            }
            Change::InputClosed { binding, before, loss } => {
                withdraw(binding, loss.is_none().then_some(Invalidation::Focus(before)));
                if loss.is_none() { self.suspend_queue(binding); } else { self.retire_queue(); }
                self.opened = None;
                keep_earlier(&mut self.interrupted, before);
                keep_earlier(&mut self.closed_before, before);
                if let Some((cause, gap)) = loss {
                    self.loss = Some(CoverageLossReport { binding, before, cause, gap });
                }
            }
            Change::Invalidated { binding, before, reason } => {
                withdraw(binding, match reason {
                    Revocation::Foreground => Some(Invalidation::Foreground(before)),
                    Revocation::Focus => Some(Invalidation::Focus(before)),
                    _ => None,
                });
                self.retire_queue();
                self.opened = None;
                keep_earlier(&mut self.interrupted, before);
                keep_earlier(&mut self.closed_before, before);
                self.focus_deadline = None;
                match reason {
                    Revocation::Requested | Revocation::Environment | Revocation::Stopping => {}
                    // D-8 A: a target change is a transition. Before admission the
                    // candidate is prepared again within its readiness budget.
                    Revocation::Foreground | Revocation::Focus | Revocation::LateNotice
                        if session.started() => self.require_source_change(binding.epoch),
                    Revocation::Foreground | Revocation::Focus | Revocation::LateNotice => {}
                    reason => return Err(revocation_failure(reason).ok_or(Failure::Protocol)?),
                }
            }
            Change::Closed { binding, before } => {
                withdraw(binding, None);
                keep_earlier(&mut self.interrupted, before);
                keep_earlier(&mut self.closed_before, before);
                self.focus_deadline = None;
                self.geometry_revision = None;
                // Before admission the startup candidate stays pending (D-8 A).
                if active.is_none() && session.started()
                    && self.pending.as_ref().is_some_and(|pending| pending.epoch == binding.epoch)
                {
                    self.abandon_preparation(binding.epoch);
                }
            }
            // D-8 A: a target change during preparation is a transition.
            // Before admission the candidate is prepared again within its
            // readiness budget. After admission the preparation is dropped,
            // the epoch stays closed and the foreground is classified fresh.
            Change::PrepareRejected { binding } => {
                if session.started() {
                    if active.is_some() || self.pending.as_ref().is_none_or(|pending| pending.epoch != binding.epoch) {
                        return Err(Failure::Protocol);
                    }
                    self.abandon_preparation(binding.epoch);
                }
            }
            Change::Stopped => return Err(Failure::PeerExited),
        }
        Ok(())
    }

    /// Hand up to `WORK_PER_POLL` collector observations to the ingress and
    /// stage the open visit's context deliveries.
    fn poll_observations(&mut self) -> Result<()> {
        let Some(host) = self.host.as_mut() else { return Ok(()); };
        let (frames, session) = (self.frames, self.session_status);
        let restrict = |visit, before| restrict_visit(frames, session, &self.coverage, visit, before);
        for _ in 0..WORK_PER_POLL {
            let Some((arrived, observation)) = host.next_observation()? else { break; };
            if let Some(recovered) = host.observation(&observation, arrived)?
                && self.ingress.as_ref().is_some_and(|ingress| ingress.can_synchronize(recovered.binding, recovered.completed))
            {
                self.recovered = Some(recovered);
            }
            let same_visit = if let Some(ingress) = &mut self.ingress {
                ingress.observation(&observation, arrived, restrict)?
            } else { false };
            if same_visit && self.opened.is_none() {
                cut_at_notice(&observation, &mut self.closed_before, restrict);
            }
            let point = matches!(&observation, Observation::Item { evidence: ContextEvidence::PointerUia { read, .. }, .. }
                if self.ingress.as_ref().is_some_and(|ingress|
                    crate::platform::windows::context::same_pointer_visit(read.binding.visit, ingress.visit()))
                    && read.completed_qpc.is_none_or(|stamp| stamp <= arrived));
            if (point || (same_visit && self.opened.is_some()))
                && !matches!(observation, Observation::Progress { .. } | Observation::Item { evidence: ContextEvidence::Held(_), .. })
            {
                self.queue.push(arrived, ContextDelivery::Observation(observation));
            }
        }
        Ok(())
    }

    /// Hand the collector's input to the ingress while a visit is open, or
    /// while the closing visit's input still drains before admission.
    fn poll_input(&mut self, active: Option<AdmissionBoundary>) -> Result<()> {
        let Some(host) = self.host.as_mut() else { return Ok(()); };
        if self.opened.is_some() || (active.is_none() && self.closed_before.is_some()
            && (host.awaiting_close() || host.binding().is_none()))
        {
            let (frames, session) = (self.frames, self.session_status);
            drain_input(host, &mut self.ingress, |visit, before| restrict_visit(frames, session, &self.coverage, visit, before), false)?;
        }
        Ok(())
    }

    /// Staging pressure ends the open visit before its earliest lost
    /// record: the visit is restricted, interrupted and revoked.
    fn revoke_on_pressure(&mut self, context: &mut Context<'_>) -> Result<()> {
        let Some(host) = self.host.as_mut() else { return Ok(()); };
        let (frames, session) = (self.frames, self.session_status);
        let restrict = |visit, before| restrict_visit(frames, session, &self.coverage, visit, before);
        let pressure = self.ingress.as_ref().and_then(Ingress::pressure_before);
        if let Some(before) = pressure { keep_earlier(&mut self.closed_before, before); }
        if let Some(before) = pressure
            && let Some(opened) = self.opened.take()
        {
            context.discard_elevated_clipboard(None);
            restrict(opened.binding, before);
            keep_earlier(&mut self.interrupted, before);
            keep_earlier(&mut self.closed_before, before);
            self.queue.retire(&mut self.closed_before, restrict);
            SourceChange::request_once(&mut self.change, session, opened.binding.epoch);
            host.revoke(before)?;
        }
        Ok(())
    }

    /// Drop the staged context deliveries (`ContextQueue::retire`).
    fn retire_queue(&mut self) {
        let (frames, session) = (self.frames, self.session_status);
        self.queue.retire(&mut self.closed_before, |visit, before| restrict_visit(frames, session, &self.coverage, visit, before));
    }

    fn environment(host: &mut Host, previous: &mut u64, bits: u32, at: QpcTick,
        cleanup_deadline_qpc: Option<QpcTick>,
    ) -> Result<()> {
        let bits = EnvironmentChange::pending_checks(bits);
        for change in [EnvironmentChange::SessionEnding, EnvironmentChange::Session, EnvironmentChange::Display, EnvironmentChange::Settings] {
            if bits & change.bit() == 0 { continue; }
            let sequence = previous.checked_add(1).and_then(NonZeroU64::new).ok_or(Failure::Protocol)?;
            host.environment(EnvironmentRevision { sequence, changed_qpc: at, change, cleanup_deadline_qpc })?;
            *previous = sequence.get();
            if change == EnvironmentChange::SessionEnding { break; }
        }
        Ok(())
    }

    /// Record the suspends the live collector has outlived. A suspend notice
    /// without its resume may still precede the sleep itself, so the collector
    /// can yet die across it (D3).
    fn mark_live(&mut self) {
        let marks = self.session_status.power().selector.receive(&mut self.power);
        let outstanding = marks.sequence != 0 && marks.resume.is_none();
        self.live_suspends = marks.sequence - u64::from(outstanding);
    }

    fn progress(&mut self, pump: QpcTick) -> Result<Progress> {
        if let Some(at) = self.session_status.controller_progress() { self.controller_progress = at; }
        let controller = self.controller_progress;
        let now = clock::qpc().map_err(|_| Failure::Supervisor)?;
        Ok(Progress { now, controller, pump })
    }

    fn suspend_queue(&mut self, binding: VisitBinding) {
        let (frames, session) = (self.frames, self.session_status);
        self.queue.close_scope(&mut self.closed_before,
            |visit, before| restrict_visit(frames, session, &self.coverage, visit, before), Some(binding));
    }

    fn interrupt(&mut self, before: QpcTick) {
        self.interrupt_scope(before, false);
    }

    fn interrupt_scope(&mut self, before: QpcTick, focus_only: bool) {
        if focus_only && let Some(binding) = self.ingress.as_ref().map(Ingress::visit) {
            self.suspend_queue(binding);
        } else { self.retire_queue(); }
        if self.opened.take().is_some() {
            keep_earlier(&mut self.interrupted, before);
        }
        if let Some(ingress) = &self.ingress {
            keep_earlier(&mut self.closed_before, before);
            restrict_scope(self.frames, self.session_status, &self.coverage, ingress.visit(), before, focus_only);
        }
    }
}

impl Drop for Selector<'_> {
    fn drop(&mut self) {
        // An early error may bypass the ordinary pause/Stop drain.
        let _ = self.coverage.finish(self.session_status, None);
    }
}

fn restrict_visit(frames: &FramePolicy, session: &WorkerSession, coverage: &VisitCoverage, visit: VisitBinding, before: QpcTick) {
    restrict_scope(frames, session, coverage, visit, before, false);
}

fn focus_only(status: &Status) -> bool {
    matches!(status, Status::FocusSuspended { .. } | Status::Invalidated { reason: Revocation::Focus, .. })
}

fn restrict_scope(frames: &FramePolicy, session: &WorkerSession, coverage: &VisitCoverage, visit: VisitBinding,
    before: QpcTick, keys_only: bool) {
    if keys_only { coverage.restrict_focus_input(visit, before); } else { coverage.restrict_input(visit, before); }
    frames.restrict_elevated(visit, before);
    if let Some(time) = frames.origin().and_then(|clock| clock.time(before).ok()) {
        coverage.restrict(session, visit, time);
    }
}

fn drain_closed_lanes(
    host: &mut Host, ingress: &mut Option<Ingress>, cutoff: &mut Option<QpcTick>, frames: &FramePolicy,
    session: &WorkerSession, coverage: &VisitCoverage, stopped: bool,
) -> Result<bool> {
    let restrict = |visit, before| restrict_visit(frames, session, coverage, visit, before);
    let mut context_exited = false;
    for _ in 0..WORK_PER_POLL {
        let (arrived, record) = match host.next_observation() {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(Failure::PeerExited) if stopped => { context_exited = true; break; }
            Err(failure) => return Err(failure),
        };
        let Some(ingress) = ingress.as_mut() else { continue; };
        if ingress.observation(&record, arrived, restrict)? {
            cut_at_notice(&record, cutoff, restrict);
        }
    }
    let input_exited = drain_input(host, ingress, restrict, stopped)?;
    if let Some(before) = ingress.as_ref().and_then(Ingress::pressure_before) {
        keep_earlier(cutoff, before);
    }
    Ok(context_exited && input_exited)
}

/// Hand input directly from the transport to the `ingress`; without one a
/// record is dropped. Returns whether the input lane exited, which ends the
/// drain only once the collector `stopped`.
fn drain_input(
    host: &mut Host, ingress: &mut Option<Ingress>, restrict: impl Fn(VisitBinding, QpcTick) + Copy, stopped: bool,
) -> Result<bool> {
    for _ in 0..screen_fix_native_observation::channel::EVIDENCE_SLOTS {
        let record = match host.next_input() {
            Ok(Some(record)) => record,
            Ok(None) => break,
            Err(Failure::PeerExited) if stopped => return Ok(true),
            Err(failure) => return Err(failure),
        };
        let Some(ingress) = ingress.as_mut() else { continue; };
        let now = clock::qpc().map_err(|_| Failure::Supervisor)?;
        match record {
            Some(record) => ingress.input(record, now, restrict)?,
            None => ingress.malformed(restrict),
        }
    }
    Ok(false)
}

/// A native notice of a visit whose input closed ends its coverage, and the
/// closing `cutoff`, before the notice's first possible receipt.
fn cut_at_notice(observation: &Observation, cutoff: &mut Option<QpcTick>, restrict: impl Fn(VisitBinding, QpcTick)) {
    if let Observation::Item { evidence: ContextEvidence::Notice(notice), .. } = observation {
        keep_earlier(cutoff, notice.first_qpc);
        restrict(notice.visit, notice.first_qpc);
    }
}

/// Restrict the visit that `status` closed, invalidated, suspended or sent
/// to a resync, before the stamp it names; the closing `cutoff` of the
/// staging `ingress` visit falls to that stamp too.
fn apply_status_restriction(
    status: &Status, now: QpcTick, ingress: Option<&Ingress>, cutoff: &mut Option<QpcTick>,
    restrict: impl Fn(VisitBinding, QpcTick),
) {
    if let Some((visit, before)) = status_restriction(status, now) {
        restrict(visit, before);
        if ingress.is_some_and(|ingress| ingress.visit() == visit) {
            keep_earlier(cutoff, before);
        }
    }
}

fn revocation_failure(reason: Revocation) -> Option<Failure> {
    match reason {
        Revocation::RequiredAccess => Some(Failure::TargetAccess),
        Revocation::NativeFailure => Some(Failure::NativeOwnerLost),
        Revocation::WitnessLost => Some(Failure::Witness),
        Revocation::Expired => Some(Failure::LeaseExpired),
        _ => None,
    }
}

fn closing_resync(status: &Status, now: QpcTick, admitted: Option<VisitBinding>) -> Option<CoverageLossReport> {
    let Status::ResyncRequired { previous, visit, first_uncovered, resync_after_qpc, cause, native_gap } = status else {
        return None;
    };
    if admitted != Some(*previous) || first_uncovered > resync_after_qpc || *resync_after_qpc > now
        || !super::visit::next_resync(*previous, *visit).ok()?
    {
        return None;
    }
    Some(CoverageLossReport { binding: *previous, before: *first_uncovered, cause: *cause, gap: *native_gap })
}

fn status_restriction(status: &Status, now: QpcTick) -> Option<(VisitBinding, QpcTick)> {
    let (visit, before) = match status {
        Status::Invalidated { visit, before_qpc, .. } | Status::Closed { visit, before_qpc }
        | Status::FocusSuspended { visit, before_qpc } => (*visit, *before_qpc),
        Status::ResyncRequired { previous, first_uncovered, resync_after_qpc, .. } if *resync_after_qpc <= now =>
            (*previous, *first_uncovered),
        _ => return None,
    };
    (before <= now).then_some((visit, before))
}

fn same_grant(left: VisitBinding, right: VisitBinding) -> bool {
    left.epoch == right.epoch && left.source_generation == right.source_generation && left.grant == right.grant
        && left.foreground == right.foreground && left.witness_revision == right.witness_revision
}

fn required_registration(registration: InputRegistration, pen_hid: bool) -> bool {
    registration.required_ready() && (!pen_hid || registration.pen_hid)
}

fn geometry(topology: &BufferTopology, session: &WorkerSession, foreground: WindowProcess) -> Option<GeometryId> {
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    let monitor = unsafe { MonitorFromWindow(foreground.hwnd().0, MONITOR_DEFAULTTONEAREST) };
    let snapshot = topology.snapshot()?;
    let target = snapshot.outputs.as_ref()?.iter().find(|output| output.identity == monitor as usize);
    let selected = session.config().monitors();
    target.and_then(|target| selected.iter().find(|monitor| monitor.key == target.key))
        .and_then(|monitor| topology.geometry(monitor.id))
        .or_else(|| selected.iter().find_map(|monitor| topology.geometry(monitor.id)))
}

struct Classifier {
    request: channel::Sender<WindowProcess>,
    completed: channel::Receiver<(WindowProcess, Foreground)>,
    current: Option<(WindowProcess, Foreground)>,
    pending: Option<WindowProcess>,
    checked_at: Option<Instant>,
}

impl Classifier {
    fn start(config: &ResolvedCaptureConfig) -> Result<Self> {
        let owner = StaticLease::claim(&CLASSIFIER_ACTIVE).ok_or(Failure::Busy)?;
        let config = config.clone();
        let (request, mut incoming) = channel::channel(Default::default());
        let (done, completed) = channel::channel(Default::default());
        thread::Builder::new().name("recording-foreground-classification".into()).spawn(crate::devlog::inherit(move || {
            let _owner = owner;
            incoming.bind();
            // Selector.pending allows exactly one request until its reply is consumed.
            loop {
                let proof = match incoming.try_recv() {
                    Ok(proof) => proof,
                    Err(PopError::Closed) => break,
                    Err(PopError::Empty) => { incoming.wait(None); continue; }
                };
                let value = classify_expected_foreground(&config, Some(proof));
                if matches!(done.send_counted((proof, value), |_| ()), Delivery::Closed) { break; }
            }
        })).map_err(|_| Failure::Supervisor)?;
        Ok(Self { request, completed, current: None, pending: None, checked_at: None })
    }

    fn poll(&mut self) -> Result<Option<&Foreground>> {
        self.poll_window(WindowProcess::foreground())
    }

    fn invalidate(&mut self) {
        self.current = None;
        // Keep the outstanding request until its reply is drained, but
        // reject that result even if the same HWND has returned.
        self.checked_at = None;
    }

    fn poll_window(&mut self, foreground: Option<WindowProcess>) -> Result<Option<&Foreground>> {
        if self.current.as_ref().is_some_and(|(proof, _)| Some(*proof) != foreground)
            || self.pending.is_some_and(|proof| Some(proof) != foreground)
        {
            self.invalidate();
        }
        match self.completed.try_recv() {
            Ok((proof, value)) => {
                let requested = self.pending.take() == Some(proof);
                let consistent = match &value {
                    Foreground::Approved(approval) => approval.window() == proof,
                    _ => true,
                };
                if requested && self.checked_at.is_some() && consistent && Some(proof) == foreground {
                    self.current = Some((proof, value));
                }
            }
            Err(PopError::Empty) => {}
            Err(PopError::Closed) => return Err(Failure::Supervisor),
        }
        if let Some(proof) = foreground && self.pending.is_none()
            && (self.current.is_none() || self.checked_at.is_none_or(|when| when.elapsed() >= ACCESS_RECHECK))
            && self.request.send_or_return(proof, |_| ()).is_ok()
        {
            self.pending = Some(proof);
            self.checked_at = Some(Instant::now());
        }
        Ok(self.current.as_ref().map(|(_, value)| value))
    }
}

/// One dev.log line for a visit lifecycle change, with the visit's grant,
/// source generation and epoch and the session time of its QPC bound.
fn log_change(change: &Change) {
    let visit = |binding: &VisitBinding| format!("epoch={} generation={} grant={}",
        binding.epoch.0, binding.source_generation, binding.grant);
    let at = |qpc: QpcTick| crate::devlog::session_us(qpc);
    match change {
        Change::Configured => devlog!("elevated", "collector configured"),
        Change::Registered { binding, at: registered, registration, held } => devlog!("elevated",
            "visit registered {} at_us={:?} held={held:?} registration={registration:?}", visit(binding), at(*registered)),
        Change::InputOpened { binding, completed, coverage, .. } => devlog!("elevated",
            "visit input opened {} at_us={:?} coverage={:?} coverage_before_us={:?}", visit(binding), at(*completed),
            coverage.reason, at(coverage.before_qpc)),
        Change::InputClosed { binding, before, loss } => devlog!("elevated", "visit input closed {} before_us={:?} cause={:?} gap={:?}",
            visit(binding), at(*before), loss.as_ref().map(|(cause, _)| *cause),
            loss.as_ref().and_then(|(_, gap)| gap.as_ref()).map(|gap| (gap.producer, gap.cause))),
        Change::Invalidated { binding, before, reason } => devlog!("elevated", "visit invalidated {} before_us={:?} revocation={reason:?}",
            visit(binding), at(*before)),
        Change::Closed { binding, before } => devlog!("elevated", "visit closed {} before_us={:?}", visit(binding), at(*before)),
        Change::PrepareRejected { binding } => devlog!("elevated", "prepare rejected: the target changed {}", visit(binding)),
        Change::Stopped => devlog!("elevated", "collector stopped"),
        Change::None | Change::ReadRejected { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_resync_only_reports_the_admitted_visit_and_its_immediate_successor() {
        let previous = VisitBinding {
            epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN,
            witness_revision: 0, foreground: ForegroundApproval::fixture_ordinary().window().into(),
            focus_generation: screen_fix_protocol::FocusGeneration(1), focus_revision: 0,
            resync_revision: NonZeroU64::MIN,
        };
        let next = VisitBinding { resync_revision: NonZeroU64::new(2).unwrap(), ..previous };
        let status = |visit| Status::ResyncRequired {
            previous, visit, first_uncovered: QpcTick(40), resync_after_qpc: QpcTick(50),
            cause: CoverageReason::UncertifiedSource, native_gap: None,
        };
        let report = closing_resync(&status(next), QpcTick(50), Some(previous)).unwrap();
        assert_eq!(report.binding, previous);
        assert_eq!(report.before, QpcTick(40));
        assert_eq!(report.cause, CoverageReason::UncertifiedSource);
        assert!(closing_resync(&status(next), QpcTick(49), Some(previous)).is_none());
        assert!(closing_resync(&status(next), QpcTick(50), Some(next)).is_none());
        assert!(closing_resync(&status(previous), QpcTick(50), Some(previous)).is_none());
        assert!(closing_resync(&status(VisitBinding { epoch: AdmissionEpoch(2), ..next }), QpcTick(50), Some(previous)).is_none());
    }

    #[test]
    fn old_classification_cannot_restore_a_returning_window() {
        returning_window(false);
        returning_window(true);
    }

    fn returning_window(explicit_withdrawal: bool) {
        let (request, mut incoming) = channel::channel(Default::default());
        let (done, completed) = channel::channel(Default::default());
        let mut classifier = Classifier { request, completed, current: None, pending: None, checked_at: None };
        let approval = ForegroundApproval::fixture_ordinary();
        let proof = approval.window();
        assert!(classifier.poll_window(Some(proof)).unwrap().is_none());
        assert!(incoming.try_recv().unwrap() == proof);
        if explicit_withdrawal {
            classifier.invalidate();
        } else {
            // Foreground disappears while even the first approval is in flight.
            assert!(classifier.poll_window(None).unwrap().is_none());
        }
        assert!(classifier.poll_window(Some(proof)).unwrap().is_none());
        assert!(incoming.is_empty());
        done.send((proof, Foreground::Approved(approval)));
        assert!(classifier.poll_window(Some(proof)).unwrap().is_none());
        assert!(incoming.try_recv().unwrap() == proof);
        done.send((proof, Foreground::Unapproved));
        assert!(matches!(classifier.poll_window(Some(proof)), Ok(Some(Foreground::Unapproved))));
    }

    #[test]
    fn target_change_keeps_startup_deadline_and_only_withdraws_matching_resume() {
        let until = Instant::now() + READINESS;
        let epoch = AdmissionEpoch(3);
        let mut candidate = Some(Pending { epoch, approval: ForegroundApproval::fixture_ordinary(), until });
        assert!(!Pending::withdraw(&mut candidate, epoch, false));
        assert_eq!(candidate.as_ref().unwrap().until, until);
        assert!(!Pending::withdraw(&mut candidate, AdmissionEpoch(2), true));
        assert!(Pending::withdraw(&mut candidate, epoch, true));
        assert!(candidate.is_none());
        assert!(!Pending::withdraw(&mut candidate, epoch, true));
    }
}
