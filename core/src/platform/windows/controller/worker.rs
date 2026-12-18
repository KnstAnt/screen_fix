//! `WorkerSession`, the recording workers' view of the lifecycle, and the
//! recording worker thread. The source methods are in `source.rs`, the
//! startup admission check in `startup.rs`.

use crate::package::diagnostics::cause::technical_error;

use std::{
    io,
    sync::{
        Arc,
        mpsc::SyncSender,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::mpsc;

use screen_fix_native_observation::StaticLease;
use screen_fix_protocol::ipc::InputRegistration;

use crate::{
    CaptureError,
    capture::save::{FixtureSave, FixtureSaveResult},
    config::ResolvedCaptureConfig,
    devlog::devlog,
    package::{
        diagnostics::{Failure, FailureComponent, ReportOutcome},
        metadata::{InputBlindReason, LostActivity},
        outcome::HealthKind,
    },
    platform::windows::{ProbeError, clock, unavailable},
    protocol::{ClockOrigin, MessageTickAnchor, MonitorId, QpcTick, SaveId, SessionTimeUs},
    session::{
        AdmissionBoundary, ReadyVideo, SessionPhase, SessionResult, StartupStep, VideoReport,
        WindowCoverage,
        fault::{FaultClass, FaultReport, PendingFaults},
    },
};

use super::{
    PowerState, disk, failure,
    facts::{CompletePublication, Facts},
    lifecycle::{FramesOpening, Lifecycle, request_stop},
};

#[derive(Clone, Default)]
pub(super) struct CorrectionInput {
    pub disk: Option<disk::Sample>,
    limits: Option<super::PackageLimits>,
}

// WorkerSession clones used by codec callbacks share their thread's last
// delivery. A weak identity prevents carrying state into another attempt.
struct LocalCorrection {
    power: PowerState,
    attempt: std::sync::Weak<Lifecycle>,
    owner: super::CorrectionOwner,
    input: CorrectionInput,
}

thread_local! {
    static CORRECTION: std::cell::RefCell<Option<LocalCorrection>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone)]
pub(crate) struct WorkerSession {
    pub(super) health: Option<crate::package::journal::CaptureHealthSender>,
    pub(super) launch: Option<SyncSender<super::media::LaunchRequest>>,
    pub(super) correction: Option<(Arc<std::sync::OnceLock<Instant>>, Option<Instant>)>,

    pub(super) updates: Option<super::super::pipeline::channel::Sender<super::ControllerUpdates>>,
    pub(super) reports: Option<super::super::pipeline::channel::Sender<PendingFaults>>,
    pub(super) lifecycle: Arc<Lifecycle>,
    pub(super) config: Arc<ResolvedCaptureConfig>,
    pub(super) ready: SyncSender<()>,
    pub(super) wake: Arc<screen_fix_native_observation::wake::WakeEvent>,
}

#[derive(Clone, Copy)]
pub(in crate::platform::windows) struct RecordingStart {
    pub elevated: bool,
    pub clock: ClockOrigin,
    pub boundary: AdmissionBoundary,
}

#[derive(Clone, Copy)]
pub(in crate::platform::windows) struct Receipt {
    pub qpc: QpcTick,
    pub clock: ClockOrigin,
    pub boundary: AdmissionBoundary,
    pub tick_anchor: Option<MessageTickAnchor>,
}

#[derive(Clone, Copy)]
pub(crate) struct VideoFailure {
    pub monitor: MonitorId,
    pub at: Option<SessionTimeUs>,
    pub failure: Failure,
}

#[derive(Clone, Copy)]
pub(crate) struct InputFailure {
    pub operation: &'static str,
    /// The detection receipt.
    pub at: SessionTimeUs,
    /// The earliest missing receipt: the start of the blind interval.
    pub first_missing: SessionTimeUs,
    pub failure: Failure,
    pub reason: InputBlindReason,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "dev-log", derive(Debug))]
pub(in crate::platform::windows) enum PauseProducer {
    Input,
    Capture(MonitorId),
    Video(MonitorId),
    Stills,
}

#[derive(Clone, Copy, serde::Serialize)]
pub(in crate::platform::windows) struct PausedVideo {
    pub monitor: MonitorId,
    pub first_paused_slot: u64,
    pub fps: u32,
}

impl PausedVideo {
    pub(in crate::platform::windows) fn end_exclusive(self, closed: SessionTimeUs, next: SessionTimeUs) -> Option<u64> {
        let us = next.0.checked_sub(closed.0)?;
        let slots = (i128::from(us) * i128::from(self.fps) + 999_999).div_euclid(1_000_000);
        self.first_paused_slot.checked_add(u64::try_from(slots).ok()?)
    }
}

pub(in crate::platform::windows) enum Admission {
    Starting,
    Open(Receipt),
    Closed(Option<AdmissionBoundary>),
}

pub(in crate::platform::windows) struct FixtureNotice {
    pub signal: FixtureSave,
    pub id: SaveId,
    pub receipt: Receipt,
    reply: Option<SyncSender<FixtureSaveResult>>,
}

impl FixtureNotice {
    pub(in crate::platform::windows) fn new(
        signal: FixtureSave, id: SaveId, receipt: Receipt,
    ) -> (Self, std::sync::mpsc::Receiver<FixtureSaveResult>) {
        let (reply, result) = std::sync::mpsc::sync_channel(1);
        (Self { signal, id, receipt, reply: Some(reply) }, result)
    }

    pub(in crate::platform::windows) fn finish(mut self, result: FixtureSaveResult) {
        if let Some(reply) = self.reply.take() { let _ = reply.try_send(result); }
    }
}

impl Drop for FixtureNotice {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.try_send(Err(crate::capture::save::FixtureSaveError::AdmissionClosed));
        }
    }
}

impl WorkerSession {
    #[cfg(test)]
    pub(in crate::platform::windows) fn still_fixture(root: std::path::PathBuf) -> Self {
        use crate::config::{CapturePace, ClipboardMode, DisplayKey, ResolvedProfile, SelectedMonitor};
        let profile = ResolvedProfile::m1_stub(std::num::NonZeroU16::MIN, vec![], ClipboardMode::Disabled, CapturePace::Fps30).unwrap();
        let config = ResolvedCaptureConfig::new(root, vec![SelectedMonitor {
            id: MonitorId(1), key: DisplayKey::new("still-burst-fixture").unwrap(),
        }], profile, vec![]).unwrap();
        Self { health: None, launch: None, correction: None, updates: None, reports: None, lifecycle: Arc::new(Lifecycle::new([0; 4])), config: Arc::new(config),
            ready: mpsc::sync_channel(1).0, wake: std::sync::Arc::new(screen_fix_native_observation::wake::WakeEvent::new(false).unwrap()) }
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_repair_ready(&self) {
        let mut facts = self.lifecycle.lock();
        let boundary = AdmissionBoundary { epoch: crate::protocol::AdmissionEpoch(1),
            qpc: crate::protocol::QpcTick(1), time: SessionTimeUs(1) };
        facts.status.phase = SessionPhase::Stopping;
        facts.bounds.closed = Some(boundary); facts.bounds.stop = Some(boundary);
        facts.completed_prefix = Some(boundary);
        facts.stop_deadline = Some(Instant::now() + Duration::from_secs(10));
        self.lifecycle.publish_correction_limits(&facts);
        drop(facts);
        self.fixture_repair_disk();
    }
    // A standalone fixture can transfer a role to another thread or run
    // consecutive owners inline. Publish a fresh controller sample at handoff.
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_repair_handoff(&self) {
        self.lifecycle.publish_correction_limits(&self.lifecycle.lock());
        self.fixture_repair_disk();
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_repair_disk(&self) {
        self.disk_sample(disk::Reading { latest: disk::Sample { started: Instant::now(), available_bytes: Some(u64::MAX) }, last_low: None, answer: None });
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn connect_fixture_pipeline(&self, pipeline: Arc<super::super::pipeline::Pipeline>) {
        assert!(self.lifecycle.pipeline.set(pipeline).is_ok());
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_boundary(&self, receipt: Receipt, closed: bool) {
        let mut facts = self.lifecycle.lock();
        let previous = facts.bounds.closed;
        let prior_open = facts.bounds.opened.filter(|open| open.epoch == receipt.boundary.epoch);
        facts.clock.tick_anchor = receipt.tick_anchor;
        let initial = facts.bounds.origin.get().is_none();
        assert_eq!(*facts.bounds.origin.get_or_init(|| receipt.clock), receipt.clock);
        facts.bounds.opened = Some(if closed { prior_open.unwrap_or(receipt.boundary) } else { receipt.boundary });
        if closed {
            facts.source.close_elevated(receipt.boundary.epoch);
            facts.close_source_interval(receipt.boundary);
        } else {
            facts.bounds.closed = None;
            facts.bounds.closing_tick_anchor = None;
        }
        self.pipeline_notify().publish_boundaries(super::super::pipeline::Boundaries {
            origin: initial.then_some(receipt.clock),
            source_change: (!closed).then(|| facts.source.open_change_input(receipt.boundary.epoch)),
            input_opening: (!closed).then_some(super::super::pipeline::InputOpening { elevated: facts.source.elevated_epoch == Some(receipt.boundary.epoch), ..receipt.into() }),
            cutoff: closed.then_some((receipt.boundary, super::super::pipeline::InputOpening { boundary: prior_open.unwrap_or(receipt.boundary), tick_anchor: receipt.tick_anchor, elevated: facts.source.elevated_epoch == Some(receipt.boundary.epoch) })),
            reopened: previous.filter(|_| !closed).map(|cut| (cut, receipt.boundary)),
            ..Default::default()
        });
        if closed { self.pipeline_notify().input_processed(receipt.boundary); }
        facts.status.phase = if closed { SessionPhase::Paused } else { SessionPhase::Recording };
        self.lifecycle.publish_correction_limits(&facts);
        drop(facts);
        self.pipeline_notify().publish(super::super::pipeline::Event::Control);
    }
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_stop(&self, receipt: Receipt) {
        let mut facts = self.lifecycle.lock();
        facts.status.phase = SessionPhase::Stopping;
        facts.clock.tick_anchor = receipt.tick_anchor;
        if facts.bounds.closed.is_none() { facts.close_source_interval(receipt.boundary); }
        let cutoff = facts.bounds.closed.unwrap();
        facts.bounds.stop = Some(receipt.boundary);
        self.pipeline_notify().publish_boundaries(super::super::pipeline::Boundaries { cutoff: Some((cutoff, super::super::pipeline::InputOpening { boundary: facts.bounds.opened.unwrap_or(cutoff), tick_anchor: facts.bounds.closing_tick_anchor, elevated: facts.source.elevated_epoch == Some(cutoff.epoch) })), stop_receipt: Some(receipt.boundary), drain_limits: Some(facts.drain_limits()), stopped: Some(false), ..Default::default() });
        self.pipeline_notify().input_processed(cutoff);
        self.lifecycle.publish_correction_limits(&facts);
        drop(facts);
        self.pipeline_notify().publish(super::super::pipeline::Event::Control);
    }
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_control_receiver(&self) -> Arc<screen_fix_native_observation::wake::WakeEvent> {
        self.wake.clone()
    }
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_capture_paused(&self, id: MonitorId) -> bool {
        self.lifecycle.lock().pause.prefix.finished.contains(&PauseProducer::Capture(id))
    }
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_suspend_resume(&self) {
        self.lifecycle.environment.power.fixture_suspend_resume();
        self.pipeline_notify().publish(super::super::pipeline::Event::Control);
    }

    pub(in crate::platform::windows) fn pipeline_notify(&self) -> super::super::pipeline::Notify {
        self.lifecycle.pipeline_notify()
    }

    /// Wake the controller. The auto-reset event coalesces consecutive signals.
    pub(in crate::platform::windows) fn wake(&self) {
        let _ = self.wake.set();
    }

    pub(in crate::platform::windows) fn controller_progress(&self) -> Option<QpcTick> {
        self.lifecycle.controller_progress.0.pop().ok()
    }

    pub(in crate::platform::windows) fn bind_correction_input(&self, owner: super::CorrectionOwner) {
        CORRECTION.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_some_and(|local| local.attempt.as_ptr() == Arc::as_ptr(&self.lifecycle)
                && local.owner as usize == owner as usize) { return; }
            *slot = Some(LocalCorrection { power: PowerState::default(),
                attempt: Arc::downgrade(&self.lifecycle), owner, input: Default::default(),
            });
        });
    }

    pub(super) fn correction_input(&self) -> CorrectionInput {
        CORRECTION.with(|slot| {
            let mut slot = slot.borrow_mut();
            // Standalone fixtures run repair inline without the package thread.
            #[cfg(test)]
            if self.launch.is_none() && slot.as_ref().is_none_or(|local| local.attempt.as_ptr() != Arc::as_ptr(&self.lifecycle)) {
                *slot = Some(LocalCorrection { power: PowerState::default(),
                    attempt: Arc::downgrade(&self.lifecycle),
                    owner: super::CorrectionOwner::Final, input: Default::default(),
                });
            }
            let Some(local) = slot.as_mut().filter(|local| local.attempt.as_ptr() == Arc::as_ptr(&self.lifecycle))
                else { return CorrectionInput::default(); };
            let inbox = &self.lifecycle.corrections[local.owner as usize];
            if let Ok(sample) = inbox.disk.pop() { local.input.disk = Some(sample); }
            if let Ok(limits) = inbox.limits.pop() { local.input.limits = limits; }
            local.input.clone()
        })
    }

    pub(super) fn disk_sample(&self, reading: disk::Reading) {
        let sample = reading.latest;
        if let Some(updates) = &self.updates {
            updates.send(super::ControllerUpdates { disk: Some(reading), ..Default::default() });
        }
        for inbox in &self.lifecycle.corrections { let _ = inbox.disk.force_push(sample); }
        self.pipeline_notify().correction_changed();
        self.wake();
    }

    pub(in crate::platform::windows) fn closing(&self) -> bool {
        self.lifecycle.closing()
    }

    pub(in crate::platform::windows) fn stop_requested(&self) -> bool {
        self.lifecycle.stop_requested()
    }

    pub(in crate::platform::windows) fn started(&self) -> bool {
        self.attempt_origin().is_some()
    }

    /// Report an attempt failure or an activity loss. An attempt failure runs the Stop path.
    pub(in crate::platform::windows) fn report_fault(&self, report: FaultReport) {
        let report = if report.class() == FaultClass::Attempt {
            let published = self.lifecycle.first_attempt.set(report);
            self.request_stop();
            match published {
                Ok(()) => return,
                Err(additional) => additional,
            }
        } else {
            report
        };
        if let Some(input) = &self.reports {
            input.send(PendingFaults::one(report));
            let _ = self.wake.set();
            return;
        }
        #[cfg(test)]
        self.lifecycle.lock().record_fault(report);
    }

    pub(in crate::platform::windows) fn attempt_failed(&self) -> bool {
        self.lifecycle.first_attempt.get().is_some()
    }

    pub(in crate::platform::windows) fn milestone(&self, milestone: super::Milestone) -> Result<(), CaptureError> {
        if let Some(launch) = &self.launch
            && launch.try_send(super::media::LaunchRequest::Finalize(milestone)).is_ok()
        {
            self.wake();
            Ok(())
        } else {
            Err(self.report_disconnected())
        }
    }

    pub(in crate::platform::windows) fn first_attempt_error(&self) -> Option<CaptureError> {
        self.lifecycle.first_attempt.get().map(FaultReport::error)
    }

    pub(in crate::platform::windows) fn report_disconnected(&self) -> CaptureError {
        // A missing controller cannot supply the input losses, health totals
        // or publication limits. Never reconstruct its report from worker state.
        let error = failure("Receive recording report", "The controller closed before returning the recording report.");
        self.report_fault(FaultReport::attempt(&error));
        if let Some(first) = self.first_attempt_error()
            && !first.failure().same_cause(&error.failure())
        {
            return first.with_additional_failure(error.failure());
        }
        error
    }

    #[cfg(test)]
    fn fixture_report(&self) -> super::ReportSnapshot {
        let mut facts = self.lifecycle.lock();
        super::source::receive_source_failure(&self.lifecycle, &mut facts);
        let mut outcome = facts.reports.faults.outcome();
        if outcome.error.is_none() {
            outcome.error = self.lifecycle.first_attempt.get().map(FaultReport::error);
        }
        super::ReportSnapshot { omitted_health: facts.reports.omitted_health, limits: super::PackageLimits::from_facts(&facts), faults: outcome, clock: facts.attempt_clock(), input_report: None, video_reports: Vec::new(),
            source: super::source::source_evidence(&facts) }
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fault_outcome(&self) -> crate::session::fault::FaultOutcome { self.fixture_report().faults }

    #[cfg(test)]
    pub(in crate::platform::windows) fn finalization_deadline(&self) -> Option<Instant> {
        self.lifecycle.lock().finalization_deadline().into_iter()
            .chain(self.lifecycle.session_end_stop_deadline()).min()
    }

    // A Windows shutdown can precede the controller's terminal publication.
    pub(in crate::platform::windows) fn capture_drain_limits(
        &self, mut limits: super::super::pipeline::DrainLimits,
    ) -> super::super::pipeline::DrainLimits {
        if let Some(end) = self.lifecycle.session_end_stop_deadline() {
            limits.stop = Some(limits.stop.map_or(end, |at| at.min(end)));
            limits.finalization = Some(limits.finalization.map_or(end, |at| at.min(end)));
            limits.forced = Some(limits.forced.map_or(end, |at| at.min(end)));
            limits.segment = limits.segment.into_iter().chain(self.lifecycle.session_end_segment_deadline()).min();
        }
        limits
    }

    pub(in crate::platform::windows) fn still_cleanup_deadline(&self, limits: &super::PackageLimits) -> Option<Instant> {
        limits.forced.into_iter().chain(self.lifecycle.session_end_stop_deadline()).min()
    }

    pub(in crate::platform::windows) fn package_deadline(&self, limits: &super::PackageLimits) -> Option<Instant> {
        limits.finalization.into_iter().chain(self.still_cleanup_deadline(limits))
            .chain(limits.first_suspend.as_ref().and_then(|first| first.get().copied())).min()
    }

    pub(in crate::platform::windows) fn report_still_drain(&self, event: super::StillDrainUpdate) {
        self.send_update(super::ControllerUpdates { stills: vec![event], ..Default::default() });
    }

    /// Retain the first suspend deadline for both installation participants.
    pub(in crate::platform::windows) fn watch_installation_suspend(&self, recipients: [super::super::pipeline::channel::Sender<Instant>; 2]) {
        self.lifecycle.environment.power.watch_installation(recipients);
    }

    pub(in crate::platform::windows) fn power(&self) -> &super::environment::PowerChannels {
        &self.lifecycle.environment.power
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn segment_deadline(&self) -> Option<Instant> {
        self.lifecycle.lock().segment_deadline.into_iter().chain(self.lifecycle.session_end_segment_deadline()).min()
    }

    pub(in crate::platform::windows) fn mark_input_prefix(&self, cutoff: AdmissionBoundary) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("pause_prefix", "send input cutoff={cutoff:?} qpc={:?}", crate::platform::windows::clock::qpc().ok());
        #[cfg(test)]
        if self.updates.is_none() {
            self.lifecycle.lock().accept_input_prefix(cutoff, &self.pipeline_notify());
            return;
        }
        self.send_update(super::ControllerUpdates { input_processed: Some(cutoff), ..Default::default() });
    }

    pub(in crate::platform::windows) fn segment_closed_at_pause(&self, cutoff: AdmissionBoundary, monitor: MonitorId, closed: Instant) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("pause_prefix", "send segment monitor={monitor:?} cutoff={cutoff:?} qpc={:?}", crate::platform::windows::clock::qpc().ok());
        self.send_update(super::ControllerUpdates {
            pause: vec![super::PauseUpdate::Segment(cutoff, monitor, closed)], ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn video_boundary(&self, cutoff: AdmissionBoundary, range: PausedVideo) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("pause_prefix", "send range monitor={:?} cutoff={cutoff:?} qpc={:?}", range.monitor, crate::platform::windows::clock::qpc().ok());
        self.pipeline_notify().video_boundary(cutoff, range);
        self.send_update(super::ControllerUpdates {
            pause: vec![super::PauseUpdate::Range(cutoff, range)], ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn finish_pause(&self, cutoff: AdmissionBoundary, producer: PauseProducer) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("pause_prefix", "send finished producer={producer:?} cutoff={cutoff:?} qpc={:?}", crate::platform::windows::clock::qpc().ok());
        #[cfg(test)]
        if self.updates.is_none() {
            let mut facts = self.lifecycle.lock();
            if paused_at(&facts, cutoff) { facts.pause.prefix.finished.insert(producer); }
            self.wake();
            return;
        }
        self.send_update(super::ControllerUpdates {
            pause: vec![super::PauseUpdate::Finished(cutoff, producer)], ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn take_fixture_saves(&self) -> impl Iterator<Item = FixtureNotice> + '_ {
        std::iter::from_fn(|| self.lifecycle.fixture_saves.0.pop().ok()).take(super::MAX_FIXTURE_SAVES)
    }

    pub(in crate::platform::windows) fn reject_pending_fixture_saves(&self) {
        for notice in self.take_fixture_saves() {
            notice.finish(Err(crate::capture::save::FixtureSaveError::AdmissionClosed));
        }
    }

    pub(in crate::platform::windows) fn close_fixture_saves(&self) {
        self.lifecycle.fixture_saves.0.close();
        self.reject_pending_fixture_saves();
    }

    pub(in crate::platform::windows) fn window_coverage(&self, coverage: WindowCoverage) {
        self.send_coverage(super::CoverageUpdates { survey: Some((Instant::now(), coverage)), ..Default::default() });
    }

    /// The focused approved window moved onto only unselected displays
    /// (`true`) or onto a selected one (`false`) during Recording; the
    /// admission coverage's unselected count follows it.
    pub(in crate::platform::windows) fn focused_window_unselected(&self, unselected: bool) {
        let mut change = super::CoverageUpdates::default();
        if unselected { change.away = Some(Instant::now()); } else { change.returned = Some(Instant::now()); }
        self.send_coverage(change);
    }

    fn send_coverage(&self, coverage: super::CoverageUpdates) {
        if let Some(updates) = &self.updates {
            updates.send(super::ControllerUpdates { coverage, ..Default::default() });
            self.wake();
        }
    }

    pub(super) fn send_update(&self, update: super::ControllerUpdates) {
        if let Some(updates) = &self.updates {
            updates.send(update);
            self.wake();
        }
    }

    pub(in crate::platform::windows) fn startup_step(&self, step: StartupStep) {
        self.send_update(super::ControllerUpdates { startup: Some(step), ..Default::default() });
    }

    pub(in crate::platform::windows) fn video_ready(&self, video: ReadyVideo) {
        if let Some(updates) = &self.updates {
            let batch = super::ControllerUpdates { video: std::collections::BTreeMap::from([(video.monitor, (Instant::now(), video))]), ..Default::default() };
            updates.send(batch);
            self.wake();
        }
    }

    pub(in crate::platform::windows) fn input_ready(&self, registration: InputRegistration, required_ready: bool) {
        if let Some(updates) = &self.updates {
            updates.send(super::ControllerUpdates {
                registration: Some((registration, required_ready)), ..Default::default()
            });
            self.wake();
        }
    }

    pub(in crate::platform::windows) fn windows_evidence(&self, evidence: crate::platform::WindowsEvidence) {
        self.send_update(super::ControllerUpdates { windows: Some(evidence), ..Default::default() });
    }

    pub(in crate::platform::windows) fn config(&self) -> &ResolvedCaptureConfig {
        &self.config
    }

    pub(in crate::platform::windows) fn ready(&self) -> Result<(), ProbeError> {
        self.ready.try_send(())
            .map_err(|_| unavailable("The session controller did not accept readiness"))?;
        self.wake();
        Ok(())
    }

    /// The worker reports this after its local producers and journals have
    /// finished the admitted prefix. The publication decision reads the same fact.
    pub(in crate::platform::windows) fn complete_prefix(&self, cutoff: AdmissionBoundary) {
        self.send_update(super::ControllerUpdates { completed_prefix: Some(cutoff), ..Default::default() });
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn begin_repair(&self) -> io::Result<()> {
        self.lifecycle.begin_repair(&mut self.lifecycle.lock())
    }

    pub(in crate::platform::windows) fn check_repair(&self) -> io::Result<()> {
        self.check_media_repair_state(false)
    }

    /// The single live correction owner uses the existing bounded software
    /// chain alongside capture. It never grants capture a longer Stop budget.
    pub(in crate::platform::windows) fn check_media_repair(&self) -> io::Result<()> {
        self.check_media_repair_state(true)
    }

    pub(in crate::platform::windows) fn start_correction(&self, owner: super::CorrectionOwner) -> io::Result<Self> {
        let mut operation = self.clone();
        // Binding is idempotent for this owner and attempt, including
        // standalone inline repairs. Keep its power cursor across operations.
        self.bind_correction_input(owner);
        operation.correction = Some(CORRECTION.with(|slot| {
            let mut slot = slot.borrow_mut();
            let local = slot.as_mut().expect("correction input just bound");
            self.power().watch_correction(owner, &mut local.power)
        }));
        operation.check_media_repair()?;
        Ok(operation)
    }

    fn correction_deadline(&self) -> Option<Instant> {
        let (first, initial) = self.correction.as_ref()?;
        first.get().copied().into_iter().chain(*initial).min()
    }

    pub(in crate::platform::windows) fn media_repair_deadline(&self) -> Option<Instant> {
        self.repair_deadline(&self.correction_input())
    }

    fn repair_deadline(&self, input: &CorrectionInput) -> Option<Instant> {
        let deadline = input.limits.as_ref().and_then(|limits| {
            if limits.first_suspend.is_some() { self.package_deadline(limits) } else { limits.forced }
        });
        deadline.into_iter().chain(self.correction_deadline())
            .chain(self.lifecycle.session_end_stop_deadline()).min()
    }

    /// Waiting for proof still owns unfinished correction. A stalled disk
    /// sampler must not leave that wait alive after its evidence expires.
    pub(in crate::platform::windows) fn media_repair_wait_deadline(&self) -> Option<Instant> {
        let input = self.correction_input();
        let lifecycle = self.repair_deadline(&input);
        let disk = input.disk.and_then(|sample|
            sample.started.checked_add(super::disk::MAX_SAMPLE_AGE)?.checked_add(Duration::from_nanos(1)));
        lifecycle.into_iter().chain(disk).min()
    }

    fn check_media_repair_state(&self, live: bool) -> io::Result<()> {
        let input = self.correction_input();
        let deadline = self.repair_deadline(&input);
        if input.limits.as_ref().is_none_or(|limits| !live && limits.first_suspend.is_none())
            || self.attempt_failed()
            || deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            #[cfg(test)]
            eprintln!("Repair interrupted on {:?}: live={live} limits={} suspended={} failed={} expired={} disk_sample={}",
                std::thread::current().id(), input.limits.is_some(),
                input.limits.as_ref().is_some_and(|limits| limits.first_suspend.is_some()),
                self.attempt_failed(), deadline.is_some_and(|until| Instant::now() >= until), input.disk.is_some());
            return Err(technical_error(io::ErrorKind::Other, "Recording repair was interrupted"));
        }
        let disk = input.disk.ok_or_else(|| technical_error(io::ErrorKind::Other, "Repair disk space is unknown"))?;
        if disk.started.elapsed() > super::disk::MAX_SAMPLE_AGE
            || disk.available_bytes.is_none_or(|bytes| bytes < super::disk::PAUSE_BELOW)
        {
            return Err(technical_error(io::ErrorKind::Other, "Recording repair has insufficient verified disk space"));
        }
        Ok(())
    }

    /// The package owner calls this after final sealed revision validation,
    /// replacement and removal of superseded sensitive files have succeeded.
    pub(in crate::platform::windows) fn repaired(&self, revision: u64) -> io::Result<()> {
        self.check_repair()?;
        #[cfg(test)]
        if self.updates.is_none() {
            let mut facts = self.lifecycle.lock();
            let repair = facts.repair.as_mut().ok_or_else(|| technical_error(io::ErrorKind::Other, "Repair was not started"))?;
            repair.verified_revision = Some(revision);
            return Ok(());
        }
        self.send_update(super::ControllerUpdates { repaired: Some(revision), ..Default::default() });
        Ok(())
    }

    pub(in crate::platform::windows) fn manifest_ready(&self) {
        self.send_update(super::ControllerUpdates { manifest_ready: true, ..Default::default() });
    }

    pub(in crate::platform::windows) fn request_stop(&self) {
        let _ = request_stop(&self.lifecycle, &self.wake, "worker request or attempt failure");
    }

    pub(in crate::platform::windows) fn video_failed(&self, monitor: MonitorId, failure: Failure,
        prefix: &mut super::super::pipeline::InputPrefix) -> VideoFailure {
        prefix.refresh();
        self.video_failure(monitor, failure, Some(prefix))
    }

    pub(in crate::platform::windows) fn video_failure(&self, monitor: MonitorId, failure: Failure,
        prefix: Option<&mut super::super::pipeline::InputPrefix>) -> VideoFailure {
        let at = prefix.as_ref().and_then(|p| p.origin()).or_else(|| self.attempt_origin())
            .and_then(|clock| clock.time(clock::qpc().ok()?).ok());
        let entry = VideoFailure { monitor, at, failure };
        if let Some(at) = at {
            self.send_health(crate::package::finalize::video_failure_health(failure, monitor, at), prefix);
        }
        self.send_activity(super::ActivityUpdate::Video(monitor));
        self.report_fault(FaultReport::activity(LostActivity::Required, failure, Some(monitor), at));
        entry
    }

    pub(in crate::platform::windows) fn set_video_report(&self, monitor: MonitorId, outcome: ReportOutcome) {
        self.send_activity(super::ActivityUpdate::VideoReport(VideoReport { monitor, outcome }));
    }

    fn send_activity(&self, event: super::ActivityUpdate) {
        self.send_update(super::ControllerUpdates { activities: vec![event], ..Default::default() });
    }

    /// A capture or video health condition written to the context stream when
    /// it occurs (CTX-7). Before the session clock exists it stays only in the
    /// manifest. Conditions beyond the bound are counted as `omitted_health`.
    pub(in crate::platform::windows) fn report_health(
        &self, kind: HealthKind, failure: Failure, monitor: Option<MonitorId>, ongoing: bool,
        mut prefix: Option<&mut super::super::pipeline::InputPrefix>,
    ) {
        // Initial negotiation can report before the prefix is connected.
        // Refresh the existing owner input before sampling the local tick.
        let origin = prefix.as_deref_mut().and_then(|input| {
            input.refresh();
            input.origin()
        });
        let Some(detected) = origin.and_then(|clock| clock.time(clock::qpc().ok()?).ok()) else {
            devlog!("health", "dropped before the session clock {kind:?} monitor={:?} operation={:?}",
                monitor.map(|monitor| monitor.0), failure.operation());
            return;
        };
        self.send_health(crate::package::journal::HealthRecord {
            kind, failure, detected, first_affected: Some(detected), ongoing, monitor, count: None,
        }, prefix);
    }

    fn send_health(&self, record: crate::package::journal::HealthRecord,
        prefix: Option<&mut super::super::pipeline::InputPrefix>) {
        let pause = prefix.and_then(|input| input.health_pause(record.detected));
        if self.health.as_ref().is_none_or(|sender| sender.try_send((record, pause)).is_err()) {
            record.devlog("omitted from Context");
            self.send_update(super::ControllerUpdates { omitted_health: 1, ..Default::default() });
        }
    }

    pub(in crate::platform::windows) fn report_encoder_attempt(
        &self, history: &mut crate::package::metadata::EncoderNegotiation, monitor: MonitorId, attempt: crate::package::metadata::EncoderAttempt,
    ) {
        devlog!("video", "encoder negotiation m{} name={:?} software={} source={:?} size={:?} fps={} strategy={:?} type_index={:?} qualified={} cause={:?} hresult={:?}",
            monitor.0, attempt.name, attempt.software, attempt.source, attempt.size, attempt.fps,
            attempt.strategy, attempt.type_index, attempt.qualified, attempt.cause, attempt.native_code);
        history.push(monitor, attempt);
    }


    pub(in crate::platform::windows) fn input_failed(&self, order: usize, failure: InputFailure) {
        self.send_activity(super::ActivityUpdate::Input(order, failure));
        self.report_fault(FaultReport::activity(LostActivity::Required, failure.failure, None, Some(failure.first_missing)));
    }

    pub(in crate::platform::windows) fn set_input_report_for(&self, failure: InputFailure, outcome: ReportOutcome) {
        self.send_activity(super::ActivityUpdate::InputReport(failure, outcome));
    }

    pub(in crate::platform::windows) fn hotkey_keys(&self) -> [u16; 4] { self.lifecycle.hotkey_keys }

    pub(in crate::platform::windows) fn register_repair_epochs(&self,
        sender: super::super::pipeline::channel::Sender<super::super::live_repair::Epoch>) -> Result<(), ProbeError> {
        self.lifecycle.repair_epochs.set(sender).map_err(|_| unavailable("Live correction was already registered"))
    }

    /// Register the frames merge owner before the controller can start.
    pub(in crate::platform::windows) fn register_frames(&self, opening: FramesOpening) -> Result<(), ProbeError> {
        self.lifecycle.frames_opening.set(opening)
            .map_err(|_| unavailable("The frames merge owner was already registered"))
    }

    pub(in crate::platform::windows) fn buffer_endpoint(&self) -> Result<&super::environment::BufferEndpoint, ProbeError> {
        self.lifecycle.environment.buffer.get().ok_or_else(|| unavailable("The CPU buffer is not initialized"))
    }

    pub(in crate::platform::windows) fn refresh_displays(&self, topology: &super::super::display::topology::SurveyOwner,
        next: &mut Instant) -> Option<Duration> {
        if self.lifecycle.closing() { return None; }
        let changed = super::environment::take_display_change();
        if changed || Instant::now() >= *next {
            topology.refresh();
            *next = Instant::now() + Duration::from_secs(1);
        }
        Some(next.saturating_duration_since(Instant::now()))
    }

    /// Ask the standard helper for a fresh registration check; its next
    /// environment record attests the result (E4).
    pub(in crate::platform::windows) fn request_input_check(&self) {
        let bit = crate::protocol::ipc::EnvironmentChange::Settings.bit();
        self.lifecycle.environment.input.send(bit);
        self.pipeline_notify().wake_buffer();
    }

    pub(in crate::platform::windows) fn take_input_environment(&self) -> u32 {
        self.lifecycle.environment.input.take()
    }

    pub(in crate::platform::windows) fn take_elevated_environment(&self) -> u32 {
        let bits = self.lifecycle.environment.elevated.take();
        // The terminal revision is sent once by begin_stop, even if the
        // live selector never runs again. It supersedes pending checks.
        if bits & crate::protocol::ipc::EnvironmentChange::SessionEnding.bit() != 0 { 0 } else { bits }
    }

    pub(in crate::platform::windows) fn session_end_qpc(&self, fallback: QpcTick) -> Option<QpcTick> {
        self.lifecycle.environment.session_end.get().map(|end| end.cutoff.as_ref().copied().unwrap_or(fallback))
    }

    /// One local slot per correction owner and attempt. A pre-Start miss
    /// leaves it empty so the next service pass can observe admission.
    pub(in crate::platform::windows) fn correction_origin(&self, local: &mut Option<ClockOrigin>) -> Option<ClockOrigin> {
        if local.is_none() { *local = self.attempt_origin(); }
        *local
    }

    pub(in crate::platform::windows) fn attempt_origin(&self) -> Option<ClockOrigin> {
        self.lifecycle.origin.get().copied()
    }


}

/// The session is paused at `cutoff`.
#[cfg(test)]
fn paused_at(facts: &Facts, cutoff: AdmissionBoundary) -> bool {
    facts.status.phase == SessionPhase::Paused && facts.bounds.closed == Some(cutoff)
}

impl Lifecycle {
    /// Called only after capture, conversion, codec, still and journal owners
    /// have joined. The original Stop deadline must not already have expired.
    pub(super) fn begin_repair(&self, facts: &mut Facts) -> io::Result<()> {
        self.apply_session_end_deadlines(facts);
        if facts.status.phase != SessionPhase::Stopping || facts.bounds.closed.is_none()
            || facts.completed_prefix != facts.bounds.closed || facts.repair.is_some()
            || facts.complete_publication != CompletePublication::Awaiting
            || facts.clock.failed || self.first_attempt.get().is_some()
            || facts.finalization_deadline().is_none_or(|deadline| Instant::now() >= deadline)
        {
            return Err(technical_error(io::ErrorKind::Other, "Recording owners did not finish in time to enter repair"));
        }
        let mut power = PowerState::default();
        let (first_suspend, initial) = self.environment.power.watch_correction(super::CorrectionOwner::Final, &mut power);
        let marks = power.marks;
        let stop_qpc = facts.bounds.stop.map(|boundary| boundary.qpc);
        let unhandled_suspend = marks.sequence != 0 && (marks.resume.is_none()
            || marks.suspend.zip(stop_qpc).is_none_or(|(suspended, stopped)| suspended >= stopped));
        let hard_deadline = initial.into_iter().chain(unhandled_suspend.then(|| power.cleanup_deadline())).min();
        // Keep the ordinary Stop bound until admission. Installing the watch can
        // expose a suspend or shutdown that was absent from the first check.
        self.apply_session_end_deadlines(facts);
        let deadline = facts.finalization_deadline().into_iter()
            .chain(facts.pause.suspend.cleanup).chain(hard_deadline).chain(first_suspend.get().copied()).min();
        if self.first_attempt.get().is_some() {
            return Err(technical_error(io::ErrorKind::Other, "Recording failed before final repair"));
        }
        if deadline.is_none_or(|at| Instant::now() >= at) {
            return Err(technical_error(io::ErrorKind::TimedOut, "The recording deadline expired before final repair"));
        }
        facts.repair = Some(super::facts::Repair { first_suspend, hard_deadline, verified_revision: None });
        self.publish_correction_limits(facts);
        Ok(())
    }

    pub(super) fn authorize_complete_publication(&self, facts: &mut Facts) -> io::Result<()> {
        match facts.complete_publication {
            CompletePublication::Awaiting => {}
            CompletePublication::Expired => return Err(publication_timeout()),
            CompletePublication::Authorized => return Err(technical_error(io::ErrorKind::Other, "Complete publication was already authorized")),
        }
        if facts.clock.failed {
            return Err(technical_error(io::ErrorKind::Other, "The session clock or lifecycle controller failed"));
        }
        if let Some(fault) = self.first_attempt.get() {
            return Err(technical_error(io::ErrorKind::Other, fault.operation()));
        }
        if facts.status.phase != SessionPhase::Stopping || facts.bounds.stop.is_none()
            || facts.bounds.closed.is_none() || facts.completed_prefix != facts.bounds.closed
        {
            return Err(technical_error(io::ErrorKind::Other, "The recording worker did not finish the admitted producer prefixes"));
        }
        if facts.repair.as_ref().is_some_and(|repair| repair.verified_revision.is_none()) {
            return Err(technical_error(io::ErrorKind::Other, "The final foreground revision was not repaired and verified"));
        }
        // Read the notification timestamp directly at admission, even if the
        // controller has yet to observe the wake. A notification published after
        // this decision can shorten later waits, but cannot revoke authorization.
        self.apply_session_end_deadlines(facts);
        let deadline = facts.finalization_deadline();
        if deadline.is_none() && facts.repair.is_none() {
            return Err(technical_error(io::ErrorKind::Other, "The recording Stop deadline is missing"));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            facts.complete_publication = CompletePublication::Expired;
            return Err(publication_timeout());
        }
        // The metadata owner applies this one decision. A later deadline cannot revoke it.
        facts.complete_publication = CompletePublication::Authorized;
        Ok(())
    }

}

fn publication_timeout() -> io::Error {
    technical_error(io::ErrorKind::TimedOut, "The recording deadline expired before Complete publication")
}

/// The recording worker's finish time and result.
pub(super) type WorkerOutcome = (Instant, Result<SessionResult, CaptureError>);

/// The metadata owner returns its result directly on exit.
pub(super) struct MetadataWorker {
    thread: thread::JoinHandle<WorkerOutcome>,
}

struct WorkerExit {
    wake: Arc<screen_fix_native_observation::wake::WakeEvent>,
}

impl Drop for WorkerExit {
    fn drop(&mut self) {
        let _ = self.wake.set();
    }
}

impl MetadataWorker {
    pub(super) fn spawn(
        endpoint: WorkerSession, controls: super::ControlInbox, decision: super::PublicationDecision, lease: Arc<StaticLease>,
        log_input: crate::devlog::LogInput,
    ) -> Result<Self, CaptureError> {
        let thread = thread::Builder::new().name("recording-metadata".into())
            .spawn(crate::devlog::inherit(move || {
                let _exit = WorkerExit { wake: endpoint.wake.clone() };
                let _lease = lease;
                let result = super::super::record_attempt(&endpoint, controls, decision, log_input);
                let outcome = (Instant::now(), result);
                #[cfg(feature = "dev-log")]
                {
                    drop(_lease);
                    crate::devlog::devlog!("stop", "phase=metadata_released qpc={:?} start_available={}",
                        crate::platform::windows::clock::qpc().ok(), !super::RECORDING_OWNED.load(std::sync::atomic::Ordering::Acquire));
                }
                outcome
            }))
            .map_err(|error| CaptureError::owned(FailureComponent::Controller, "Start the metadata owner", None, error.to_string()))?;
        Ok(Self { thread })
    }

    pub(super) fn finished(&self) -> bool { self.thread.is_finished() }

    pub(super) fn join(self) -> Result<WorkerOutcome, CaptureError> {
        self.thread.join().map_err(|_| failure("Record the display", "The metadata owner terminated unexpectedly."))
    }
}


#[cfg(test)]
mod controller_update_tests {
    use super::*;
    use super::super::super::pipeline::channel::channel_with_capacity;

    #[test]
    fn late_input_report_at_the_same_microsecond_keeps_the_newer_operation() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = channel_with_capacity(Default::default(), super::super::super::pipeline::channel::CAPACITY);
        worker.updates = Some(send);
        let loss = |operation: &'static str| InputFailure {
            operation, at: SessionTimeUs(40), first_missing: SessionTimeUs(30),
            failure: failure(operation, "Input stalled").failure(), reason: InputBlindReason::ProducerStall,
        };
        let first = loss("Keyboard");
        let second = loss("Pointer");
        worker.input_failed(1, first);
        worker.input_failed(2, second);
        let saved = ReportOutcome::Saved("pointer.json".into());
        worker.set_input_report_for(second, saved.clone());
        let mut reports = super::super::ActivityReports::default();
        let mut status = crate::session::SessionStatus::default();
        reports.finish(&mut status);
        assert!(status.input_report.is_none());
        reports.apply(super::super::ControllerUpdates::drain(&mut receive).unwrap().activities, &mut status);
        assert_eq!(status.input_report.as_ref(), Some(&saved));

        worker.set_input_report_for(first, ReportOutcome::Unavailable { native_code: Some(5) });
        reports.apply(super::super::ControllerUpdates::drain(&mut receive).unwrap().activities, &mut status);
        reports.finish(&mut status);
        assert_eq!(status.input_unavailable, Some(second.operation));
        assert_eq!(status.input_report, Some(saved));
        assert_eq!(reports.inputs[&1].first_missing, SessionTimeUs(30));
        worker.input_failed(3, loss("Pen"));
        reports.apply(super::super::ControllerUpdates::drain(&mut receive).unwrap().activities, &mut status);
        assert!(status.input_report.is_none());
        reports.finish(&mut status);
        assert_eq!(status.input_report, Some(ReportOutcome::Unavailable { native_code: None }));
        assert!(!worker.stop_requested());
    }

    #[test]
    fn partial_registration_survives_startup_failure_before_controller_receipt() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = channel_with_capacity(Default::default(), super::super::super::pipeline::channel::CAPACITY);
        worker.updates = Some(send);
        let registration = InputRegistration {
            raw_keyboard: true, raw_pointer: true, keyboard_hook: true, pointer_hook: false,
            pen_hid: false, touchpad: true, multi_axis: false,
            hook_timeout: crate::protocol::ipc::HookTimeoutEvidence::Absent,
        };
        worker.startup_step(StartupStep::InputHelper);
        worker.input_ready(registration, registration.required_ready());
        worker.startup_step(StartupStep::DisplaysAndEncoders);
        worker.report_fault(FaultReport::attempt(&failure("Register input", "Missing pointer hook")));
        assert!(worker.stop_requested());
        drop(worker);
        let batch = super::super::ControllerUpdates::drain(&mut receive).unwrap();
        assert_eq!(batch.startup, Some(StartupStep::InputHelper));
        assert_eq!(batch.registration, Some((registration, false)));
        assert!(receive.try_recv().is_err());
    }
}

#[cfg(test)]
mod still_drain_tests {
    use super::*;

    #[test]
    fn merged_still_drains_finish_independently_and_ignore_late_progress() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let cutoff = AdmissionBoundary { epoch: crate::protocol::AdmissionEpoch(2), qpc: QpcTick(20), time: SessionTimeUs(20) };
        let report = |monitor, seconds, finished| worker.report_still_drain(super::super::StillDrainUpdate {
            monitor: MonitorId(monitor), cutoff, stopping: true, at: at(seconds), finished,
        });
        let mut facts = Facts::default();
        facts.stop_deadline = Some(at(10));
        report(1, 15, false);
        report(2, 19, false);
        report(1, 5, true);
        report(1, 50, false);
        for event in super::super::ControllerUpdates::drain(&mut receive).unwrap().stills { facts.apply_still_drain(event); }
        assert_eq!(facts.still_drains.len(), 1);
        assert_eq!(facts.still_drains[&MonitorId(2)], at(19));
        assert_eq!(facts.finalization_deadline(), Some(at(19)));

        report(2, 16, true);
        report(2, 18, true);
        for event in super::super::ControllerUpdates::drain(&mut receive).unwrap().stills { facts.apply_still_drain(event); }
        assert!(facts.still_drains.is_empty());
        assert_eq!(facts.finalization_deadline(), Some(at(26)));
        assert_eq!(facts.stop_deadline, Some(at(10)));
    }

    #[test]
    fn pending_activity_and_close_errors_cannot_replace_the_stop_cause() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (reports, mut inbox) = super::super::super::pipeline::channel::channel(Default::default());
        worker.reports = Some(reports);
        let mut facts = worker.lifecycle.lock();
        worker.report_fault(FaultReport::activity(LostActivity::Auxiliary,
            failure("Write image", "Image unavailable").failure(), None, None));
        assert!(!worker.stop_requested());
        worker.report_fault(FaultReport::attempt(&failure("Write journal", "Disk full")));
        assert!(worker.stop_requested());
        for operation in ["Close segment", "Close journal"] {
            worker.report_fault(FaultReport::attempt(&failure(operation, "Close failed")));
        }
        assert_eq!(inbox.depth(), 3);
        let mut batch = (0..inbox.depth()).map_while(|_| inbox.try_recv().ok())
            .reduce(|earlier, mut later| { later.merge(earlier); later }).unwrap();
        facts.receive_first_attempt();
        assert_eq!(facts.reports.faults.outcome().error.unwrap().operation(), "Write journal");
        for report in batch.reports.drain(..) { facts.record_fault(report); }
        batch.finish(&mut facts.reports.faults);
        let outcome = facts.reports.faults.outcome();
        assert_eq!(outcome.error.unwrap().operation(), "Write journal");
        // The activity is both a loss and a secondary cause. Only the primary
        // attempt failure is excluded from FaultLog::select's additional list.
        assert_eq!(outcome.activity_losses.len(), 1);
        assert_eq!(outcome.activity_losses[0].operation, "Write image");
        assert_eq!(outcome.additional.iter().map(|cause| cause.operation()).collect::<Vec<_>>(),
            ["Write image", "Close segment", "Close journal"]);
        assert!(inbox.try_recv().is_err());
    }

    #[test]
    fn disconnected_report_keeps_first_failure_without_reading_controller_facts() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, receive) = mpsc::sync_channel(1);
        worker.launch = Some(send);
        drop(receive);
        let (reports, _inbox) = super::super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
        worker.reports = Some(reports);
        let _busy = worker.lifecycle.lock();
        assert!(worker.milestone(super::super::Milestone::CleanupFinished).is_err());
        assert!(worker.attempt_failed());
        assert!(worker.closing());
        assert_eq!(worker.attempt_origin(), None);
        assert!(worker.first_attempt_error().is_some());
        assert!(worker.milestone(super::super::Milestone::CaptureEnded).is_err());
    }

    #[test]
    fn report_disconnect_does_not_replace_an_earlier_attempt_fault() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.report_fault(FaultReport::attempt(&failure("First cause", "Earlier failure")));
        worker.launch = Some(mpsc::sync_channel(1).0);
        let Err(error) = worker.milestone(super::super::Milestone::CleanupFinished) else { panic!("missing controller report"); };
        assert_eq!(error.operation(), "First cause");
        assert_eq!(error.additional_failures().len(), 1);
    }

    fn update(worker: &WorkerSession, at: Instant, finished: bool) {
        let cutoff = AdmissionBoundary { epoch: crate::protocol::AdmissionEpoch(1), qpc: QpcTick(1), time: SessionTimeUs(1) };
        worker.lifecycle.lock().apply_still_drain(super::super::StillDrainUpdate {
            monitor: MonitorId(1), cutoff, stopping: true, at, finished,
        });
    }

    #[test]
    fn empty_or_input_only_finish_does_not_extend_stop() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let stop = Instant::now() + Duration::from_secs(10);
        worker.lifecycle.lock().stop_deadline = Some(stop);
        update(&worker, Instant::now(), true);
        assert_eq!(worker.finalization_deadline(), Some(stop));
        assert!(worker.lifecycle.lock().still_finalization_until.is_none());
    }

    #[test]
    fn session_end_survives_live_environment_intake_and_preserves_ordinary_delivery() {
        use crate::protocol::ipc::EnvironmentChange;
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let signals = &worker.lifecycle.environment;
        let display = EnvironmentChange::Display.bit();
        assert_eq!(worker.session_end_qpc(QpcTick(10)), None);
        signals.elevated.send(display);
        assert_eq!(worker.take_elevated_environment(), display);
        signals.session_end.get_or_init(|| super::super::environment::SessionEnd {
            started: Instant::now(), cutoff: Ok(QpcTick(5)),
        });
        let changes = display | EnvironmentChange::SessionEnding.bit();
        signals.input.send(changes);
        signals.elevated.send(changes);
        assert_eq!(worker.session_end_qpc(QpcTick(10)), Some(QpcTick(5)));
        assert_eq!(worker.take_elevated_environment(), 0);
        assert_eq!(worker.session_end_qpc(QpcTick(10)), Some(QpcTick(5)));
        assert_eq!(EnvironmentChange::pending_checks(worker.take_input_environment()), EnvironmentChange::SessionEnding.bit());
    }

    #[test]
    fn ordinary_stop_progress_reserves_two_seconds_after_a_late_session_end() {
        use crate::platform::windows::{input::certification_until, pipeline::DrainLimits};
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let start = Instant::now();
        let fallback = start + Duration::from_millis(250);
        let mut limits = DrainLimits::default();
        assert_eq!(certification_until(&worker, limits, fallback), fallback);
        limits.stop = Some(start + Duration::from_secs(10));
        let until = start + Duration::from_secs(8);
        assert_eq!(certification_until(&worker, limits, until), until);
        worker.lifecycle.environment.session_end.get_or_init(|| super::super::environment::SessionEnd {
            started: start + Duration::from_millis(250), cutoff: Ok(QpcTick(5)),
        });
        assert_eq!(certification_until(&worker, limits, until), start + Duration::from_secs(2));
        assert_eq!(certification_until(&worker, DrainLimits::default(), fallback), fallback);
        limits.stop = Some(start + Duration::from_secs(3));
        assert_eq!(certification_until(&worker, limits, until), start + Duration::from_secs(1));
    }

    #[test]
    fn still_limit_observes_session_end_without_setting_controller_deadlines() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let started = Instant::now();
        worker.lifecycle.environment.session_end.get_or_init(|| super::super::environment::SessionEnd {
            started, cutoff: Ok(QpcTick(5)),
        });
        let limits = worker.capture_drain_limits(Default::default());
        assert_eq!(limits.forced, worker.lifecycle.session_end_stop_deadline());
        assert_eq!(limits.stop, limits.forced);
        assert_eq!(limits.finalization, limits.forced);
        assert_eq!(limits.segment, worker.lifecycle.session_end_segment_deadline());
        assert_eq!(worker.still_cleanup_deadline(&worker.fixture_report().limits), limits.forced);
        {
            let mut facts = worker.lifecycle.lock();
            assert!(facts.stop_deadline.is_none());
            assert!(facts.segment_deadline.is_none());
            assert!(facts.session_end_deadline.is_none());
            facts.pause.suspend.cleanup = Some(started);
        }
        assert_eq!(worker.still_cleanup_deadline(&worker.fixture_report().limits), Some(started));
    }

    #[test]
    fn accepted_work_gets_cleanup_but_never_changes_input_video_deadlines() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let stop = Instant::now();
        {
            let mut facts = worker.lifecycle.lock();
            facts.stop_deadline = Some(stop);
            facts.segment_deadline = Some(stop);
        }
        let until = stop + Duration::from_secs(30);
        update(&worker, until, false);
        assert_eq!(worker.finalization_deadline(), Some(until));
        update(&worker, Instant::now(), true);
        let facts = worker.lifecycle.lock();
        assert!(facts.still_drains.is_empty());
        assert_eq!(facts.stop_deadline, Some(stop));
        assert_eq!(facts.segment_deadline, Some(stop));
    }
}

#[cfg(test)]
mod repair_publication_tests {
    use super::*;
    #[test]
    fn correction_owners_share_start_even_when_final_report_disconnects() {
        use crate::protocol::{AdmissionEpoch, QpcFrequency};
        for (start, hz) in [(7_000_000_000_000_i64, 10_000_000_u64), (420_000, 1_000_000)] {
            let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
            let mut history = None;
            let mut video = None;
            assert_eq!(worker.correction_origin(&mut history), None);
            assert_eq!(worker.correction_origin(&mut video), None);
            let clock = ClockOrigin { origin_qpc: QpcTick(start), qpc_frequency: QpcFrequency(hz.try_into().unwrap()) };
            let receipt = Receipt { clock, qpc: clock.origin_qpc, tick_anchor: None, boundary: AdmissionBoundary {
                epoch: AdmissionEpoch(1), qpc: clock.origin_qpc, time: SessionTimeUs(0),
            }};
            worker.fixture_boundary(receipt, false);
            assert_eq!(worker.correction_origin(&mut history), Some(clock));
            worker.fixture_boundary(receipt, true);
            let report = super::super::JournalReport::from_facts(&worker.lifecycle.lock(), &Default::default());
            assert_eq!(report.cutoff, Some(receipt.boundary));
            assert_eq!(report.origin, Some(clock));
            worker.fixture_suspend_resume();
            let reopened = AdmissionBoundary { epoch: AdmissionEpoch(2),
                qpc: QpcTick(start + hz as i64), time: SessionTimeUs(1_000_000) };
            worker.fixture_boundary(Receipt { boundary: reopened, qpc: reopened.qpc, ..receipt }, false);
            assert_eq!(worker.correction_origin(&mut video), Some(clock));
            assert_eq!(worker.correction_origin(&mut history), Some(clock));

            // Disconnect without fabricating a controller snapshot or a RepairStart.
            worker.launch = Some(mpsc::sync_channel(1).0);
            assert!(worker.milestone(super::super::Milestone::CleanupFinished).is_err());
            assert!(worker.attempt_failed());
            let fallback = worker.attempt_origin();
            let early = QpcTick(start - (hz / 1_000_000) as i64);
            let final_clock = fallback.unwrap();
            println!("PERF_STOP correction_clock start={start} hz={hz} early_us={} early_100ns={} resume_us={} report=disconnected",
                final_clock.time(early).unwrap().0, final_clock.offset_100ns(early).unwrap(), final_clock.time(reopened.qpc).unwrap().0);
            for local in [history, video, fallback] {
                assert_eq!(local, Some(receipt.clock));
                let local = local.unwrap();
                assert_eq!(local.time(early).unwrap(), SessionTimeUs(-1));
                assert_eq!(local.offset_100ns(early).unwrap(), -10);
                assert_eq!(local.time(reopened.qpc).unwrap(), reopened.time);
            }
        }
    }

    #[test]
    fn correction_requires_admission_and_keeps_disk_and_limits_independent() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.bind_correction_input(super::super::CorrectionOwner::Final);
        worker.fixture_repair_disk();
        assert!(worker.check_media_repair().is_err());
        worker.fixture_repair_ready();
        assert!(worker.check_media_repair().is_ok());
        assert!(worker.check_repair().is_err());
        {
            let mut facts = worker.lifecycle.lock();
            facts.pause.suspend.cleanup = Some(Instant::now());
            worker.lifecycle.publish_correction_limits(&facts);
        }
        worker.fixture_repair_disk();
        assert!(worker.check_media_repair().is_err());
        {
            let mut facts = worker.lifecycle.lock();
            facts.pause.suspend.cleanup = None;
            worker.lifecycle.publish_correction_limits(&facts);
        }
        assert!(worker.check_media_repair().is_ok());
        worker.begin_repair().unwrap();
        assert!(worker.check_repair().is_ok());
        let mut facts = worker.lifecycle.lock();
        facts.status.phase = SessionPhase::Finished;
        worker.lifecycle.publish_correction_limits(&facts);
        drop(facts);
        assert!(worker.check_media_repair().is_err());
        assert!(worker.check_repair().is_err());
    }

    #[test]
    fn live_repair_scope_is_bounded_by_power_without_extending_capture_stop() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.fixture_repair_ready();
        let capture_deadline = worker.finalization_deadline();
        use super::super::super::pipeline::channel::channel_with_capacity;
        let video = worker.start_correction(super::super::CorrectionOwner::Video).unwrap();
        let (owner, mut owner_deadline) = channel_with_capacity(Default::default(), 1);
        let (frames, mut frames_deadline) = channel_with_capacity(Default::default(), 1);
        worker.watch_installation_suspend([owner, frames]);
        worker.fixture_suspend_resume();
        let bound = video.correction_deadline().expect("active correction received suspend");
        // Both readers were busy throughout two suspend/resume cycles.
        worker.fixture_suspend_resume();
        assert_eq!(owner_deadline.try_recv().unwrap(), bound);
        assert_eq!(frames_deadline.try_recv().unwrap(), bound);
        assert!(owner_deadline.try_recv().is_err());
        assert!(frames_deadline.try_recv().is_err());
        let png = worker.start_correction(super::super::CorrectionOwner::Png).unwrap();
        assert!(png.correction_deadline().is_none());
        assert_eq!(video.correction_deadline(), Some(bound));
        assert_eq!(worker.finalization_deadline(), capture_deadline);
    }

    #[test]
    fn final_repair_keeps_the_first_suspend_even_across_two_resumes() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.fixture_repair_ready();
        worker.begin_repair().unwrap();
        let limits = worker.fixture_report().limits;
        assert_eq!(worker.package_deadline(&limits), None);
        assert_eq!(worker.finalization_deadline(), None);
        worker.fixture_suspend_resume();
        let first = *limits.first_suspend.as_ref().unwrap().get().unwrap();
        worker.fixture_suspend_resume();
        assert_eq!(worker.package_deadline(&limits), Some(first));
        assert_eq!(worker.media_repair_deadline(), Some(first));
        assert_eq!(worker.finalization_deadline(), Some(first));
    }

    #[test]
    fn complete_reads_shutdown_even_before_the_controller_processes_the_wake() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.fixture_repair_ready();
        worker.begin_repair().unwrap();
        worker.repaired(17).unwrap();
        worker.lifecycle.environment.session_end.get_or_init(|| super::super::environment::SessionEnd {
            started: Instant::now() - Duration::from_secs(4), cutoff: Ok(QpcTick(5)),
        });
        let mut facts = worker.lifecycle.lock();
        assert!(facts.session_end_deadline.is_none());
        let error = worker.lifecycle.authorize_complete_publication(&mut facts).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(facts.complete_publication == CompletePublication::Expired);
    }

    #[test]
    fn complete_requires_the_final_repair_receipt_and_keeps_shutdown_bound() {
        for shutdown in [false, true] {
            let worker = WorkerSession::still_fixture(std::env::temp_dir());
            worker.fixture_repair_ready();
            worker.begin_repair().unwrap();
            worker.lifecycle.lock().stop_deadline = Some(Instant::now());
            assert!(worker.check_repair().is_ok(), "ordinary Stop expiry cannot abort repair");
            let preliminary = worker.lifecycle.authorize_complete_publication(&mut worker.lifecycle.lock()).is_ok();
            println!("PERF_STOP preliminary shutdown={shutdown} authorized={preliminary}");
            assert!(!preliminary, "preliminary work cannot publish Complete");
            worker.repaired(17).unwrap();
            if shutdown { worker.lifecycle.lock().session_end_deadline = Some(Instant::now()); }
            let revision = worker.lifecycle.lock().repair.as_ref().and_then(|repair| repair.verified_revision);
            let authorized = worker.lifecycle.authorize_complete_publication(&mut worker.lifecycle.lock()).is_ok();
            println!("PERF_STOP final shutdown={shutdown} verified={revision:?} authorized={authorized}");
            assert_eq!(authorized, !shutdown);
            // Neither a late deadline after authorization nor an expired
            // decision may admit a second replacement.
            worker.lifecycle.lock().session_end_deadline = Some(Instant::now());
            let repeated = worker.lifecycle.authorize_complete_publication(&mut worker.lifecycle.lock());
            assert!(repeated.is_err());
            let expected = if authorized { CompletePublication::Authorized } else { CompletePublication::Expired };
            assert!(worker.lifecycle.lock().complete_publication == expected);
        }
    }
}
