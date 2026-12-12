//! The controller owns session state from initialization through final status.
//! Workers receive boundaries and report readiness, completed prefixes,
//! source changes and faults through their channels.
//!
//! - `facts`: state owned by the controller thread;
//! - `lifecycle`: the lifecycle shared by all threads, and the UI's `Control`;
//! - `worker`: `WorkerSession` and the recording worker thread;
//! - `source`: capture source selection and its evidence;
//! - `startup`: the countdown and the startup admission check;
//! - `transitions`: start, pause, resume and stop;
//! - this module: the controller thread and its loop.

pub(super) mod disk;
mod environment;
mod facts;
mod lifecycle;
pub(super) mod media;
mod source;
mod startup;
pub(super) use startup::CheckReply;
mod transitions;
mod worker;

pub(super) use environment::{CorrectionOwner, AwakeElapsed, AwakeMark, BufferRequest, SuspendMarks, SuspendWatch};
pub(super) use facts::{ControlInbox, ControlPrefix};
pub(crate) use lifecycle::Control;
pub(super) use source::{ActiveSourceProof, SourceChange, SourceDispatch, SourcePreparation, VisitCoverage};
pub(super) use worker::{
    RecordingStart,
    Admission, FixtureNotice, InputFailure, PauseProducer, PausedVideo, Receipt, VideoFailure, WorkerSession,
};

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use screen_fix_native_observation::StaticLease;

use crate::{
    CaptureError,
    config::ResolvedCaptureConfig,
    devlog::devlog,
    package::diagnostics::{DiagnosticContext, FailureComponent},
    protocol::{QpcFrequency, QpcTick, UtcAnchor},
    session::{
        AdmissionBoundary, PauseReason, SessionCommand, SessionHandle, SessionPhase, SessionResult, SessionStatus, StartupStep,
        fault::{FaultOutcome, FaultReport, PendingFaults},
        hotkey::{ControlLoss, ControlNotice, ControlOutcome, HotkeyActivation, RecorderAction},
    },
    util::keep_earlier,
};

use super::{ProbeError, clock, hotkeys::ActiveHotkeys};

use facts::{CompletePublication, Facts};
use lifecycle::Lifecycle;
use crate::session::user_pause_available;
use worker::MetadataWorker;

const CONTROL_WAIT: Duration = Duration::from_millis(25);
pub(super) const MAX_FIXTURE_SAVES: usize = 8;
pub(super) const MAX_INPUT_FAILURES: usize = 4;
/// The hotkey progress gap that records a control loss (S1).
const HOTKEY_PROGRESS_GAP: Duration = Duration::from_millis(250);

// The recording worker and all nested owners retain this lease until their
// actual exit, even when the controller has stopped waiting for a result.
static RECORDING_OWNED: AtomicBool = AtomicBool::new(false);

pub(super) struct MonitorLaunch {
    pub start: mpsc::SyncSender<media::LaunchRequest>,
    pub ready: Vec<mpsc::SyncSender<super::monitor::Ready>>,
    pub admitted: Receiver<Vec<super::monitor::Ready>>,
}

struct MonitorStartup<T> {
    inputs: Vec<(Receiver<T>, Option<T>)>,
    release: Option<mpsc::SyncSender<Vec<T>>>,
}

impl<T> MonitorStartup<T> {
    fn poll(&mut self, stopping: bool) {
        if self.release.is_none() { return; }
        let mut pending = false;
        let mut failed = false;
        for (input, value) in &mut self.inputs {
            if value.is_some() { continue; }
            match input.try_recv() {
                Ok(ready) => *value = Some(ready),
                Err(mpsc::TryRecvError::Empty) => pending = true,
                Err(mpsc::TryRecvError::Disconnected) => failed = true,
            }
        }
        if (stopping || failed || !pending) && let Some(release) = self.release.take() {
            let ready = self.inputs.iter_mut().filter_map(|(_, value)| value.take()).collect();
            let _ = release.try_send(ready);
        }
    }
}

pub(super) struct RepairStart {
    pub clock: Option<crate::package::metadata::AttemptClock>,
    pub limits: PackageLimits,
}

#[derive(Clone, Default)]
pub(super) struct PackageLimits {
    forced: Option<std::time::Instant>,
    finalization: Option<std::time::Instant>,
    first_suspend: Option<std::sync::Arc<std::sync::OnceLock<std::time::Instant>>>,
}

impl PackageLimits {
    fn from_facts(facts: &facts::Facts) -> Self {
        let limits = facts.drain_limits();
        Self {
            forced: limits.forced,
            finalization: limits.finalization,
            first_suspend: facts.repair.as_ref().map(|repair| repair.first_suspend.clone()),
        }
    }
}

pub(super) struct PublicationDecision {
    pub health: crate::package::journal::CaptureHealthReceiver,
    pub monitors: MonitorLaunch,
    pub repair: Receiver<std::io::Result<RepairStart>>,
    pub complete: Receiver<std::io::Result<()>>,
}

pub(crate) fn spawn(
    config: ResolvedCaptureConfig,
    hotkeys: ActiveHotkeys,
    trigger: Option<HotkeyActivation>,
) -> Result<SessionHandle, CaptureError> {
    let lease = StaticLease::claim(&RECORDING_OWNED)
        .ok_or_else(|| failure("Start recording", "The previous recording still owns capture or output resources."))?;
    let mut facts = Facts::default();
    let lifecycle = Arc::new(Lifecycle::for_controller(hotkeys.virtual_keys(), &facts));
    let (fixture_opening, fixture_openings) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    lifecycle.fixture_opening.set(fixture_opening).map_err(|_| failure("Initialize fixture saves", "Duplicate admission channel"))?;
    let (commands, incoming) = super::pipeline::channel::channel(Default::default());
    let (status, ui_status) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    let initial = facts.status_view();
    status.send(initial.clone());
    let (wake, woken) = mpsc::sync_channel(1);
    let (complete, result) = mpsc::sync_channel(1);
    let (ready, initialized) = mpsc::sync_channel(1);
    let (reports, report_inbox) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    let (updates, update_inbox) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    let (publication, complete_decision) = mpsc::sync_channel(1);
    let (repair_command, repair_decision) = mpsc::sync_channel(1);
    let lease = Arc::new(lease);
    let (start, media_request) = mpsc::sync_channel(1);
    let media = media::MediaOwners::new(media_request, lease.clone());
    let (release, admitted) = mpsc::sync_channel(1);
    let (ready_monitors, inputs) = config.monitors().iter().map(|_| {
        let (ready, receive) = mpsc::sync_channel(1);
        (ready, (receive, None))
    }).unzip();
    let monitors = MonitorStartup { inputs, release: Some(release) };
    let (health_sender, health) = crate::package::journal::capture_health_channel(config.monitors().len());
    let decision = PublicationDecision { health, monitors: MonitorLaunch { start: start.clone(), ready: ready_monitors, admitted }, repair: repair_decision, complete: complete_decision };
    let (snapshot, snapshot_requests) = mpsc::sync_channel(1);
    let endpoint = WorkerSession {
        health: Some(health_sender.clone()),
        launch: Some(start),
        correction: None,
        encoder_history: None,
        updates: Some(updates), reports: Some(reports), snapshot: Some(snapshot),
        lifecycle: Arc::clone(&lifecycle),
        config: Arc::new(config),
        ready,
        wake: wake.clone(),
    };
    let controller_lifecycle = Arc::clone(&lifecycle);
    thread::Builder::new().name("session-controller".into()).spawn(move || {
        facts.reports.context_health = Some(health_sender);
        let log_input = crate::devlog::begin_attempt(&controller_lifecycle.origin);
        let config = endpoint.config.clone();
        let inbox = Inbox { media, monitors, repair_command: Some(repair_command), repair_ready: false, publication: Some(publication), manifest_ready: false, activities: Default::default(), source_at: None, coverage: Default::default(), disk: None, video_times: Default::default(), updates: update_inbox, status: status.clone(), last_status: initial, reports: report_inbox, snapshot_requests, commands: incoming, wake: woken, ready: initialized };
        let result = run(&controller_lifecycle, &mut facts, inbox, endpoint, hotkeys, trigger, decision, lease, log_input)
            .map_err(|error| {
                source::receive_source_failure(&controller_lifecycle, &mut facts);
                let mut context = DiagnosticContext::for_config(&config);
                context.input_registration = facts.status.input_ready;
                context.source_evidence = source::source_evidence(&facts);
                error.with_context(context)
            });
        let final_status = {
            if facts.status.phase == SessionPhase::Starting {
                controller_lifecycle.pipeline_notify().publish_boundaries(super::pipeline::Boundaries {
                    drain_limits: Some(facts.drain_limits()), stopped: Some(facts.clock.failed), ..Default::default()
                });
            }
            facts.status.outcome = result.as_ref().ok().map(|result| result.outcome);
            facts.status.phase = if result.is_ok() {
                SessionPhase::Finished
            } else {
                SessionPhase::Failed
            };
            controller_lifecycle.publish_correction_limits(&facts);
            facts.status_view()
        };
        match &result {
            Ok(result) => devlog!("session", "phase -> {:?} outcome={:?}", final_status.phase, result.outcome),
            Err(error) => devlog!("session", "phase -> {:?} error component={} operation={:?} native_code={} message={:?} additional={:?}",
                final_status.phase, error.failure().component().label(), error.operation(),
                crate::devlog::native_code(error.failure().native_code()), error.to_string(),
                error.additional_failures().iter()
                    .map(|failure| (failure.component().label(), failure.operation(), failure.native_code())).collect::<Vec<_>>()),
        }
        status.send(final_status);
        controller_lifecycle.close_startup_checks();
        controller_lifecycle.pipeline_notify().publish(super::pipeline::Event::Control);
        let _ = complete.try_send(result);
    }).map_err(|error| CaptureError::owned(FailureComponent::Controller, "Start the session controller", None, error.to_string()))?;
    let control = Control {
        lifecycle, commands, wake, fixture_openings: fixture_openings.into(),
        opening: Default::default(), next_save: Default::default(),
    };
    Ok(SessionHandle::new(result, control, ui_status))
}

#[derive(Default, Clone, Copy)]
pub(super) struct CoverageUpdates {
    survey: Option<(Instant, crate::session::WindowCoverage)>,
    returned: Option<Instant>,
    away: Option<Instant>,
}

impl CoverageUpdates {
    fn merge(&mut self, other: Self) {
        if let Some((at, value)) = other.survey && self.survey.is_none_or(|(last, _)| at > last) {
            self.survey = Some((at, value));
        }
        self.returned = self.returned.max(other.returned);
        self.away = self.away.max(other.away);
    }

    fn status(self) -> Option<crate::session::WindowCoverage> {
        let baseline = self.survey.map(|(at, _)| at);
        if baseline.is_none() && self.away.is_none() && self.returned.is_none() { return None; }
        let mut status = self.survey.map(|(_, value)| value)
            .unwrap_or(crate::session::WindowCoverage { unselected: 0, incomplete: false });
        if self.returned > baseline { status.unselected = 0; }
        if self.away > baseline.max(self.returned) { status.unselected = status.unselected.max(1); }
        Some(status)
    }
}

pub(super) enum PauseUpdate {
    Range(AdmissionBoundary, PausedVideo),
    Segment(AdmissionBoundary, crate::protocol::MonitorId, Instant),
    Finished(AdmissionBoundary, PauseProducer),
}

pub(super) enum ActivityUpdate {
    Video(crate::protocol::MonitorId),
    Input(usize, InputFailure),
    VideoReport(crate::session::VideoReport),
    InputReport(InputFailure, crate::package::diagnostics::ReportOutcome),
    Finished,
}

#[derive(Default)]
struct ActivityReports {
    inputs: std::collections::BTreeMap<usize, InputFailure>,
    input_results: std::collections::BTreeMap<(&'static str, crate::protocol::SessionTimeUs), crate::package::diagnostics::ReportOutcome>,
    finished: bool,
}

impl ActivityReports {
    fn apply(&mut self, events: Vec<ActivityUpdate>, status: &mut SessionStatus) {
        use crate::package::diagnostics::ReportOutcome;
        use crate::session::VideoReport;
        if events.is_empty() { return; }
        for event in events {
            match event {
                ActivityUpdate::Video(id) => {
                    if !status.video_unavailable.contains(&id) { status.video_unavailable.push(id); }
                }
                ActivityUpdate::Input(order, loss) => { self.inputs.entry(order).or_insert(loss); }
                ActivityUpdate::VideoReport(report) => {
                    status.video_reports.retain(|prior| prior.monitor != report.monitor);
                    status.video_reports.push(report);
                }
                ActivityUpdate::InputReport(loss, outcome) => {
                    self.input_results.insert((loss.operation, loss.at), outcome);
                }
                ActivityUpdate::Finished => self.finished = true,
            }
        }
        let unavailable = || ReportOutcome::Unavailable { native_code: None };
        if let Some((_, last)) = self.inputs.last_key_value() {
            status.input_unavailable = Some(last.operation);
            status.input_report = self.input_results.get(&(last.operation, last.at)).cloned()
                .or_else(|| self.finished.then(unavailable));
        }
        if self.finished {
            for id in &status.video_unavailable {
                if !status.video_reports.iter().any(|r| r.monitor == *id) {
                    status.video_reports.push(VideoReport { monitor: *id, outcome: unavailable() });
                }
            }
        }
    }
}

pub(super) struct ReportRequest {
    close_health: bool,
    reply: mpsc::SyncSender<ReportSnapshot>,
}

pub(in crate::platform::windows) struct ReportSnapshot {
    pub omitted_health: u64,
    pub limits: PackageLimits,
    pub faults: FaultOutcome,
    pub clock: Option<crate::package::metadata::AttemptClock>,
    pub inputs: Vec<InputFailure>,
    pub registration: Option<crate::protocol::ipc::InputRegistration>,
    pub video_reports: Vec<crate::session::VideoReport>,
    pub input_report: Option<crate::package::diagnostics::ReportOutcome>,
    pub source: Option<crate::package::metadata::SourceEvidence>,
}

#[derive(Clone, Copy)]
pub(super) struct StillDrainUpdate {
    pub monitor: crate::protocol::MonitorId,
    pub cutoff: AdmissionBoundary,
    pub stopping: bool,
    pub at: Instant,
    pub finished: bool,
}

/// Latest format for each selected monitor, independent of the Start readiness acknowledgement.
#[derive(Default)]
pub(super) struct ControllerUpdates {
    omitted_health: u64,
    completed_prefix: Option<AdmissionBoundary>,
    repair_ready: bool,
    repaired: Option<u64>,
    manifest_ready: bool,
    pause: Vec<PauseUpdate>,
    stills: Vec<StillDrainUpdate>,
    input_processed: Option<AdmissionBoundary>,
    milestones: Option<crate::package::metadata::SourceEvidence>,
    activities: Vec<ActivityUpdate>,
    startup: Option<StartupStep>,
    windows: Option<crate::platform::WindowsEvidence>,
    visits: Vec<source::SelectedInterval>,
    visit_cuts: Vec<source::VisitCut>,
    ordinary: Option<source::OrdinaryCoverage>,
    source_ready: Option<source::SelectedSource>,
    source: Option<source::DisplayUpdate>,
    registration: Option<(crate::protocol::ipc::InputRegistration, bool)>,
    coverage: CoverageUpdates,
    disk: Option<disk::Reading>,
    video: std::collections::BTreeMap<crate::protocol::MonitorId, (Instant, crate::session::ReadyVideo)>,
}

impl ControllerUpdates {
    fn merge(&mut self, mut older: Self) {
        self.visit_cuts.extend(older.visit_cuts);
        older.visits.append(&mut self.visits);
        self.visits = older.visits;
        if let Some(previous) = older.ordinary {
            match &mut self.ordinary {
                Some(current) => current.merge(previous),
                None => self.ordinary = Some(previous),
            }
        }
        if let Some(mut history) = older.milestones {
            if let Some(newer) = self.milestones.take() { source::merge_milestones(&mut history, newer); }
            self.milestones = Some(history);
        }
        if older.input_processed.is_some_and(|old| self.input_processed.is_none_or(|new| old.epoch.0 > new.epoch.0)) {
            self.input_processed = older.input_processed;
        }
        self.completed_prefix = self.completed_prefix.or(older.completed_prefix);
        self.repaired = self.repaired.or(older.repaired);
        self.omitted_health = self.omitted_health.saturating_add(older.omitted_health);
        self.repair_ready |= older.repair_ready;
        self.manifest_ready |= older.manifest_ready;
        older.stills.append(&mut self.stills);
        self.stills = older.stills;
        older.pause.append(&mut self.pause);
        self.pause = older.pause;
        older.activities.append(&mut self.activities);
        self.activities = older.activities;
        self.startup = self.startup.max(older.startup);
        self.windows = self.windows.take().or(older.windows);
        if older.source.is_some_and(|old| self.source.is_none_or(|new| old.order() > new.order())) { self.source = older.source; }
        if older.source_ready.as_ref().is_some_and(|old| self.source_ready.as_ref().is_none_or(|new| old.epoch.0 > new.epoch.0)) {
            self.source_ready = older.source_ready;
        }
        self.registration = self.registration.or(older.registration);
        self.coverage.merge(older.coverage);
        if older.disk.is_some_and(|d| self.disk.is_none_or(|new| d.latest.started > new.latest.started)) { self.disk = older.disk; }
        for (monitor, earlier) in older.video {
            let current = self.video.entry(monitor).or_insert(earlier);
            if earlier.0 > current.0 { *current = earlier; }
        }
    }
}

/// The controller thread's receiving ends.
struct Inbox {
    media: media::MediaOwners,
    monitors: MonitorStartup<super::monitor::Ready>,
    repair_command: Option<mpsc::SyncSender<std::io::Result<RepairStart>>>,
    repair_ready: bool,
    publication: Option<mpsc::SyncSender<std::io::Result<()>>>,
    manifest_ready: bool,
    activities: ActivityReports,
    source_at: Option<Instant>,
    coverage: CoverageUpdates,
    disk: Option<disk::Reading>,
    video_times: std::collections::BTreeMap<crate::protocol::MonitorId, Instant>,
    updates: super::pipeline::channel::Receiver<ControllerUpdates>,
    status: super::pipeline::channel::Sender<SessionStatus>,
    last_status: SessionStatus,
    reports: super::pipeline::channel::Receiver<PendingFaults>,
    snapshot_requests: Receiver<ReportRequest>,
    commands: super::pipeline::channel::Receiver<SessionCommand>,
    wake: Receiver<()>,
    /// The recording worker's readiness.
    ready: Receiver<()>,
}

/// Collect this turn's FIFO survivors before executing any lifecycle transition.
fn take_user_commands(
    incoming: &mut super::pipeline::channel::Receiver<SessionCommand>,
) -> [Option<SessionCommand>; super::pipeline::channel::CAPACITY] {
    let mut commands = [None; super::pipeline::channel::CAPACITY];
    for slot in &mut commands {
        let Ok(command) = incoming.try_recv() else { break; };
        *slot = Some(command);
    }
    commands
}

impl Facts {
    fn accept_input_prefix(&mut self, cutoff: AdmissionBoundary, notify: &super::pipeline::Notify) {
        if self.bounds.closed == Some(cutoff) && self.pause.prefix.input != Some(cutoff) {
            self.pause.prefix.input = Some(cutoff);
            notify.input_processed(cutoff);
        }
    }
}

impl Inbox {
    fn receive_updates(&mut self, lifecycle: &Lifecycle, facts: &mut Facts) {
        if let Ok(batch) = self.updates.try_recv() {
            facts.reports.omitted_health = facts.reports.omitted_health.saturating_add(batch.omitted_health);
            if let Some(cutoff) = batch.completed_prefix
                && facts.status.phase == SessionPhase::Stopping && facts.bounds.closed == Some(cutoff) {
                facts.completed_prefix = Some(cutoff);
            }
            if let Some(revision) = batch.repaired && let Some(repair) = &mut facts.repair {
                repair.verified_revision.get_or_insert(revision);
            }
            self.repair_ready |= batch.repair_ready;
            self.manifest_ready |= batch.manifest_ready;
            let previous = facts.still_finalization_until;
            for update in batch.stills { facts.apply_still_drain(update); }
            if previous != facts.still_finalization_until && facts.stop_deadline.is_some() {
                lifecycle.pipeline_notify().publish_drain_limits(facts.drain_limits());
            }
            for update in batch.pause {
                match update {
                    PauseUpdate::Range(cut, range) if facts.bounds.closed == Some(cut) => {
                        facts.pause.prefix.video_ranges.insert(range.monitor);
                    }
                    PauseUpdate::Segment(cut, id, at) if facts.bounds.closed == Some(cut) => {
                        facts.pause.prefix.video.entry(id).or_insert(at);
                    }
                    PauseUpdate::Finished(cut, producer) if facts.bounds.closed == Some(cut)
                        && facts.status.phase == SessionPhase::Paused => { facts.pause.prefix.finished.insert(producer); }
                    _ => {}
                }
            }
            if let Some(cutoff) = batch.input_processed {
                facts.accept_input_prefix(cutoff, &lifecycle.pipeline_notify());
            }
            self.activities.apply(batch.activities, &mut facts.status);
            for visit in batch.visits { visit.apply(facts); }
            for cut in batch.visit_cuts { cut.apply(facts); }
            if let Some(update) = batch.ordinary { update.apply(facts); }
            if let Some(history) = batch.milestones { facts.receive_source_history(history); }
            if let Some(step) = batch.startup
                && facts.status.phase == SessionPhase::Starting && !lifecycle.closing()
                && step > facts.status.startup && step < StartupStep::Ready {
                facts.status.startup = step;
            }
            if let Some(windows) = batch.windows { facts.status.windows = Some(windows); }
            if let Some(selected) = batch.source_ready { selected.apply(lifecycle, facts); }
            if let Some(update) = batch.source && self.source_at.is_none_or(|at| update.at >= at)
                && !lifecycle.closing() && update.apply(facts) {
                self.source_at = Some(update.at);
            }
            if let Some((registration, ready)) = batch.registration {
                facts.status.input_ready = Some(registration);
                facts.status.input_helper_ready = ready;
            }
            self.coverage.merge(batch.coverage);
            facts.status.window_coverage = self.coverage.status();
            if let Some(d) = batch.disk && self.disk.is_none_or(|old| old.latest.started < d.latest.started) {
                self.disk = Some(d);
                facts.status.disk_available_bytes = d.latest.available_bytes.filter(|_| d.latest.started.elapsed() <= disk::MAX_SAMPLE_AGE);
            }
            for (monitor, (at, format)) in batch.video {
                let latest = self.video_times.entry(monitor).or_insert(at);
                if at < *latest { continue; }
                *latest = at;
                let ready = &mut facts.status.ready_video;
                match ready.binary_search_by_key(&format.monitor, |entry| entry.monitor) {
                    Ok(index) => ready[index] = format,
                    Err(index) => ready.insert(index, format),
                }
            }
        }
    }

    fn publish_status(&mut self, current: SessionStatus) {
        if current != self.last_status {
            self.last_status = current.clone();
            self.status.send(current);
        }
    }

    fn receive_faults(&mut self, lifecycle: &Lifecycle, facts: &mut Facts) {
        // Acquire the snapshot request before draining: all reports preceding
        // the request must already be visible in the report channel.
        let snapshot = self.snapshot_requests.try_recv().ok();
        if snapshot.is_some() { self.receive_updates(lifecycle, facts); }
        let batch = self.reports.try_recv().ok();
        if !self.repair_ready && !self.manifest_ready && snapshot.is_none() && batch.is_none() && lifecycle.first_attempt.get().is_none() { return; }
        source::receive_source_failure(lifecycle, facts);
        facts.receive_first_attempt();
        if let Some(mut batch) = batch {
            for report in batch.reports.drain(..) { facts.record_fault(report); }
            batch.finish(&mut facts.reports.faults);
        }
        if std::mem::take(&mut self.repair_ready) && let Some(command) = self.repair_command.take() {
            let decision = lifecycle.begin_repair(facts).map(|()| RepairStart {
                clock: facts.attempt_clock(), limits: PackageLimits::from_facts(facts),
            });
            let _ = command.try_send(decision);
        }
        if std::mem::take(&mut self.manifest_ready) && let Some(publication) = self.publication.take() {
            let decision = lifecycle.authorize_complete_publication(facts);
            let _ = publication.try_send(decision);
        }
        if let Some(request) = snapshot {
            if request.close_health { facts.reports.context_health.take(); }
            let _ = request.reply.try_send(ReportSnapshot {
                omitted_health: facts.reports.omitted_health,
                limits: PackageLimits::from_facts(facts),
                faults: facts.reports.faults.outcome(), registration: facts.status.input_ready, clock: facts.attempt_clock(),
                inputs: self.activities.inputs.values().copied().collect(),
                input_report: facts.status.input_report.clone(), video_reports: facts.status.video_reports.clone(),
                source: source::source_evidence(facts),
            });
        }
    }
}

fn run(
    lifecycle: &Lifecycle,
    facts: &mut Facts,
    mut inbox: Inbox,
    endpoint: WorkerSession,
    hotkeys: ActiveHotkeys,
    trigger: Option<HotkeyActivation>,
    decision: PublicationDecision,
    lease: Arc<StaticLease>,
    log_input: crate::devlog::LogInput,
) -> Result<SessionResult, CaptureError> {
    let frequency = clock::frequency().map_err(controller_error)?;
    // Keep the environment startup order. The hub is installed before either owner starts.
    let pipeline = super::pipeline::Pipeline::new(endpoint.config.monitors().iter().map(|monitor| monitor.id));
    if lifecycle.pipeline.set(Arc::new(pipeline)).is_err() {
        return Err(failure("Initialize recording events", "Pipeline already started"));
    }
    let (environment, notifications_ready) =
        environment::Notifications::spawn(Arc::clone(&lifecycle.environment), endpoint.wake.clone(), lifecycle.pipeline_notify())?;
    let session = endpoint.clone();
    let (controls, receive) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    if let Some(activation) = trigger {
        ControlPrefix::from(ControlNotice { activation, outcome: ControlOutcome::StartRequested }).publish(&controls);
    }
    let mut worker = MetadataWorker::spawn(endpoint, ControlInbox::new(receive), decision, lease, log_input)?;
    let result = Controller {
        lifecycle, facts, session: &session, hotkeys: &hotkeys, environment: &environment, notifications_ready, frequency,
        controls, hotkey_suspends: 0, countdown: None, countdown_wait: None, admission_reply: None, pause_finished: None, disk_resume: None, disk_sample: None, subscribed: false,
    }.coordinate(&mut inbox, &mut worker);
    inbox.receive_updates(lifecycle, facts);
    inbox.receive_faults(lifecycle, facts);
    if let Err(error) = &result {
        devlog!("session", "controller failed: operation={:?} message={:?}", error.operation(), error.to_string());
        facts.record_fault(FaultReport::attempt(error));
        // A failed controller still closes admission and releases startup
        // waiters. A failed QPC sample may prevent a certified prefix.
        lifecycle.latch_stop("controller failure");
        let _ = transitions::stop(lifecycle, facts, &environment);
    }
    inbox.monitors.poll(true);
    while !worker.finished() {
        inbox.media.service(&session);
        inbox.receive_updates(lifecycle, facts);
        inbox.receive_faults(lifecycle, facts);
        let (remaining, release_session_end_wait) = {
            source::receive_source_failure(lifecycle, facts);
            facts.receive_first_attempt();
            lifecycle.apply_session_end_deadlines(facts);
            let remaining = facts.finalization_deadline().map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|| if facts.repair.is_some() { CONTROL_WAIT } else { Duration::ZERO });
            if remaining.is_zero() && facts.complete_publication != CompletePublication::Authorized {
                if worker.finished() {
                    break;
                }
                facts.complete_publication = CompletePublication::Expired;
                // The retained primary cause is never replaced by the deadline (§6.2 rule 2).
                let timeout = failure("Finish recording",
                    "The recording could not finish before its deadline. An active owner may still hold capture or output resources.");
                facts.record_fault(FaultReport::attempt(&timeout));
                return Err(retained_cause(facts.reports.faults.outcome(), timeout));
            }
            inbox.publish_status(facts.status_view());
            (remaining, remaining.is_zero() && lifecycle.session_ending())
        };
        if release_session_end_wait {
            environment.finished();
        }
        // The worker wakes the controller when it exits. Not every writer of
        // the stop deadline wakes it, so every wait stays bounded.
        let wait = if remaining.is_zero() { CONTROL_WAIT } else { remaining.min(CONTROL_WAIT) };
        let _ = inbox.wake.recv_timeout(wait);
    }
    let worker_result = worker.join();
    inbox.receive_updates(lifecycle, facts);
    inbox.receive_faults(lifecycle, facts);
    facts.receive_first_attempt();
    let reconcile = |result: Result<SessionResult, CaptureError>| {
        let outcome = facts.reports.faults.outcome();
        let Some(first) = outcome.error else { return result };
        let mut error = match result {
            Ok(_) => first,
            Err(error) => error.with_first_attempt(first),
        };
        for additional in outcome.additional {
            if !additional.same_cause(&error.failure()) && !error.additional_failures().iter().any(|cause| cause.same_cause(&additional)) {
                error = error.with_additional_failure(additional);
            }
        }
        Err(error)
    };
    let (completed, worker_result) = match worker_result {
        Ok((completed, result)) => (completed, reconcile(result)),
        Err(error) => return reconcile(Err(error)),
    };
    if facts.complete_publication == CompletePublication::Authorized {
        return worker_result;
    }
    lifecycle.apply_session_end_deadlines(facts);
    let acknowledged = match result {
        Ok(acknowledged) => acknowledged,
        // The worker composes its error from the same fault log, which already
        // holds this controller failure, so its first attempt failure is retained.
        Err(error) => return Err(worker_result.err().unwrap_or(error)),
    };
    if facts.finalization_deadline().is_some_and(|deadline| completed >= deadline) {
        let late = failure("Finish recording", "The recording owners finished after the finalization deadline.");
        facts.record_fault(FaultReport::attempt(&late));
        return Err(match worker_result {
            Err(error) => error.with_additional_failure(late.failure()),
            Ok(_) => retained_cause(facts.reports.faults.outcome(), late),
        });
    }
    let message = worker_result?;
    if let Some(cutoff) = facts.bounds.closed
        && acknowledged != Some(cutoff) && facts.completed_prefix != Some(cutoff)
    {
        let unfinished = failure("Finish recording", "The recording worker did not finish the admitted producer prefixes.");
        facts.record_fault(FaultReport::attempt(&unfinished));
        return Err(retained_cause(facts.reports.faults.outcome(), unfinished));
    }
    Ok(message)
}

/// The primary cause with every other retained cause attached for diagnostics.
fn retained_cause(outcome: FaultOutcome, fallback: CaptureError) -> CaptureError {
    let FaultOutcome { error, additional, .. } = outcome;
    additional.into_iter().fold(error.unwrap_or(fallback), CaptureError::with_additional_failure)
}

/// The controller loop and the state its steps share. The pause reasons are
/// lifecycle facts (`PauseFacts::reasons`); only `set_pause` changes them.
struct Controller<'a> {
    facts: &'a mut Facts,
    lifecycle: &'a Lifecycle,
    session: &'a WorkerSession,
    hotkeys: &'a ActiveHotkeys,
    /// Suspend sequence observed when the controller last drained its hotkeys.
    hotkey_suspends: u64,
    controls: super::pipeline::channel::Sender<ControlPrefix>,
    environment: &'a environment::Notifications,
    /// The Windows notification owner's subscription result.
    notifications_ready: Receiver<Result<(), CaptureError>>,
    frequency: QpcFrequency,
    /// The countdown start, from readiness until Start.
    countdown: Option<QpcTick>,
    /// The countdown's last logged wait (`dev-log`).
    countdown_wait: Option<startup::CountdownWait>,
    admission_reply: Option<Receiver<Result<super::preflight::ForegroundCheck, CaptureError>>>,
    /// The cutoff of a pause whose producers have all finished their prefix.
    pause_finished: Option<AdmissionBoundary>,
    /// When the user asked to resume a low-disk pause; the next disk sample
    /// taken after it decides.
    disk_resume: Option<Instant>,
    disk_sample: Option<disk::Sample>,
    /// The Windows notification owner has subscribed.
    subscribed: bool,
}

impl Controller<'_> {
    fn coordinate(
        &mut self, inbox: &mut Inbox, worker: &mut MetadataWorker,
    ) -> Result<Option<AdmissionBoundary>, CaptureError> {
        let lifecycle = self.lifecycle;
        loop {
            inbox.receive_updates(lifecycle, self.facts);
            inbox.receive_faults(lifecycle, self.facts);
            if lifecycle.session_ending() {
                lifecycle.latch_stop("session end");
            }
            self.route_hotkeys()?;
            inbox.media.service(self.session);
            inbox.monitors.poll(lifecycle.closing());
            if lifecycle.stop_requested() || worker.finished() {
                self.end_wait(lifecycle.stop_requested());
                devlog!("session", "stopping: stop_requested={}", lifecycle.stop_requested());
                transitions::stop(lifecycle, self.facts, self.environment)?;
                if let Some(&failure) = lifecycle.first_source_failure.get() {
                    return Err(CaptureError::elevated(failure));
                }
                return Ok(self.pause_finished);
            }
            lifecycle.controller_qpc.store(controller_qpc()?.0, Ordering::Release);
            self.watch_notifications()?;
            self.track_environment()?;
            let startup_hotkeys_lost = {
                let facts = &*self.facts;
                facts.status.hotkeys_unavailable && facts.status.phase == SessionPhase::Starting
            };
            if startup_hotkeys_lost {
                return Err(failure("Verify recorder hotkey availability", "The registered recorder hotkeys became unavailable before recording started."));
            }
            if self.subscribed && self.countdown.is_none() && inbox.ready.try_recv().is_ok() {
                self.facts.status.startup = StartupStep::Ready;
                self.countdown = Some(controller_qpc()?);
            }
            for command in take_user_commands(&mut inbox.commands).into_iter().flatten() {
                if lifecycle.stop_requested() {
                    break;
                }
                self.user_command(command)?;
            }
            if lifecycle.stop_requested() {
                continue;
            }
            self.update_disk(inbox.disk)?;
            let handoff = {
                let facts = &mut *self.facts;
                facts.source.receive_change() || (facts.status.phase == SessionPhase::Paused && facts.source.elevated_epoch.is_some())
            };
            if handoff {
                self.set_pause(PauseReason::ElevationTransition, true)?;
            }
            self.track_pause_prefix();
            if self.pause_overdue()? {
                return Err(failure("Finish the paused recording prefix", "A recording owner did not finish its pause prefix."));
            }
            if let Some(finished) = self.pause_finished
                && self.reopen_finished_pause(handoff, finished)?
            {
                self.pause_finished = None;
            }
            let Some(wait) = self.advance_countdown()? else {
                continue;
            };
            transitions::sample_anchors(lifecycle, self.facts)?;
            inbox.publish_status(self.facts.status_view());
            let _ = inbox.wake.recv_timeout(wait);
        }
    }

    /// Follow the Windows notification owner's subscription. An owner that
    /// failed to start or exited afterwards fails the attempt.
    fn watch_notifications(&mut self) -> Result<(), CaptureError> {
        if self.subscribed {
            if !self.environment.running() {
                return Err(failure("Monitor recording environment", "The Windows notification owner exited unexpectedly."));
            }
            return Ok(());
        }
        match self.notifications_ready.try_recv() {
            Ok(result) => {
                result?;
                self.subscribed = true;
                Ok(())
            }
            Err(mpsc::TryRecvError::Empty) => Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(failure("Monitor recording environment", "The Windows notification owner failed to start."))
            }
        }
    }

    /// Pause for every asserted environment reason and resume each one that is no
    /// longer active. A new sleep pause also bounds video finalization and the
    /// elevated collector's cleanup by the suspend budget.
    fn track_environment(&mut self) -> Result<(), CaptureError> {
        for _ in 0..environment::REASON_CAPACITY {
            let Some(state) = self.environment.next_reason() else { break; };
            if let Some(marks) = state.suspend {
                let facts = &mut *self.facts;
                if !facts.pause.reasons.contains(&PauseReason::Sleep)
                    && matches!(facts.status.phase, SessionPhase::Recording | SessionPhase::Paused)
                {
                    facts.pause.suspend.watch_segments = true;
                    keep_earlier(&mut facts.pause.suspend.cleanup, marks.cleanup_deadline());
                    self.lifecycle.publish_correction_limits(facts);
                    self.lifecycle.pipeline_notify().publish_suspend_limits(facts.drain_limits());
                }
            }
            if state.active && self.countdown.is_some() && startup::CountdownWait::holds_countdown(state.reason)
                && self.begin_wait(startup::CountdownWait::Held)
            {
                devlog!("session", "countdown held reason={:?}", state.reason);
            }
            self.set_pause_at(state.reason, state.active, state.observed)?;
        }
        Ok(())
    }

    /// `Control::submit` forwards only the user's Pause and Resume.
    fn user_command(&mut self, command: SessionCommand) -> Result<(), CaptureError> {
        match command {
            SessionCommand::Pause(PauseReason::User) => {
                // The phase may have changed since `Control::submit` accepted the pause.
                if !user_pause_available(self.facts.status.phase) {
                    return Ok(());
                }
                self.set_pause(PauseReason::User, true)
            }
            SessionCommand::Resume(PauseReason::User) => self.user_resume(),
            _ => Ok(()),
        }
    }

    /// A user Resume clears User and requests a new disk-space check.
    fn user_resume(&mut self) -> Result<(), CaptureError> {
        if self.facts.pause.reasons.contains(&PauseReason::LowDisk) {
            let request = Instant::now();
            self.disk_resume = Some(request);
            let _ = self.lifecycle.disk_resume.0.force_push(request);
        }
        self.set_pause(PauseReason::User, false)
    }

    fn update_disk(&mut self, reading: Option<disk::Reading>) -> Result<(), CaptureError> {
        let Some(reading) = reading else { return Ok(()) };
        let latest = reading.latest;
        let fresh = latest.started.elapsed() <= disk::MAX_SAMPLE_AGE;
        self.facts.status.disk_available_bytes = latest.available_bytes.filter(|_| fresh);
        let new_low = reading.last_low.is_some_and(|at| self.disk_sample.is_none_or(|old| at > old.started));
        self.disk_sample = Some(latest);
        if new_low || !fresh {
            self.set_pause(PauseReason::LowDisk, true)?;
        }
        if let Some((request, checked)) = reading.answer && self.disk_resume == Some(request) {
            self.disk_resume = None;
            if reading.permits_resume(checked, Instant::now()) {
                self.set_pause(PauseReason::LowDisk, false)?;
            }
        }
        Ok(())
    }

    fn route_hotkeys(&mut self) -> Result<(), CaptureError> {
        let (lifecycle, hotkeys) = (self.lifecycle, self.hotkeys);
        let batch = hotkeys.drain();
        let before = batch.before;
        let loss = batch.loss;
        let detected_at = controller_qpc()?;
        // A progress gap over 250 ms, sleep excluded, is a recorded control loss;
        // later activations are processed normally. The suspend sequence was read
        // at the previous drain, before the progress mark, so a missed suspend
        // makes the gap unknown rather than overdue.
        let marks = lifecycle.environment.power.snapshot();
        let since = std::mem::replace(&mut self.hotkey_suspends, marks.sequence);
        let overdue = before.is_some_and(|last| matches!(
            marks.since(AwakeMark { qpc: last, suspends: since }, detected_at, self.frequency),
            AwakeElapsed::Known(gap) if gap > HOTKEY_PROGRESS_GAP));
        // Only a stopped hotkey thread makes the hotkeys unavailable.
        let failed = batch.failed;
        for activation in batch.into_events() {
            let outcome = if lifecycle.stop_requested() {
                ControlOutcome::AlreadyStopping
            } else {
                match activation.action {
                    RecorderAction::Start => ControlOutcome::AlreadyStartingOrRecording,
                    RecorderAction::TogglePause => {
                        let (available, resumable) = {
                            let facts = &*self.facts;
                            let reasons = &facts.pause.reasons;
                            (user_pause_available(facts.status.phase),
                                reasons.contains(&PauseReason::User) || reasons.contains(&PauseReason::LowDisk))
                        };
                        if !available {
                            ControlOutcome::PauseUnavailable
                        } else if resumable {
                            self.user_resume()?;
                            ControlOutcome::ResumeRequested
                        } else {
                            self.set_pause(PauseReason::User, true)?;
                            ControlOutcome::PauseRequested
                        }
                    }
                    RecorderAction::Checkpoint => {
                        if self.facts.status.phase == SessionPhase::Recording {
                            ControlOutcome::CheckpointRequested
                        } else {
                            ControlOutcome::CheckpointUnavailable
                        }
                    }
                    RecorderAction::Stop => {
                        lifecycle.latch_stop("stop hotkey");
                        ControlOutcome::StopRequested
                    }
                }
            };
            ControlPrefix::from(ControlNotice { activation, outcome }).publish(&self.controls);
            self.facts.status.last_hotkey = Some(outcome);
        }
        let mut controls = ControlPrefix::default();
        controls.before = before;
        if let Some(loss) = loss {
            ControlLoss::merge(&mut controls.loss, loss);
        }
        if failed || overdue {
            ControlLoss::merge(&mut controls.loss, ControlLoss {
                first: before.unwrap_or(detected_at), last: detected_at, count: None,
            });
        }
        if failed {
            controls.failed = true;
            self.facts.status.hotkeys_unavailable = true;
        }
        controls.publish(&self.controls);
        Ok(())
    }
}

/// Clock and lifecycle errors on the controller path belong to the controller.
fn controller_error(error: ProbeError) -> CaptureError {
    error.to_error(FailureComponent::Controller)
}

fn controller_qpc() -> Result<QpcTick, CaptureError> {
    clock::qpc().map_err(controller_error)
}

fn controller_utc_anchor() -> Result<UtcAnchor, CaptureError> {
    clock::utc_anchor().map_err(controller_error)
}

fn failure(operation: &'static str, message: &'static str) -> CaptureError {
    CaptureError::owned(FailureComponent::Controller, operation, None, message.into())
}
