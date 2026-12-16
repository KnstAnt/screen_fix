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

pub(super) use environment::{PowerState, MonitorPower, CorrectionOwner, AwakeElapsed, AwakeMark, BufferRequest, SuspendMarks, SuspendWatch};
pub(super) use facts::{ControlInbox, ControlPrefix};
pub(crate) use lifecycle::Control;
pub(super) use source::{ActiveSourceProof, SourceChange, SourceDispatch, SourcePreparation, VisitCoverage};
pub(super) use worker::{
    RecordingStart,
    Admission, FixtureNotice, InputFailure, PauseProducer, PausedVideo, Receipt, VideoFailure, WorkerSession,
};

#[cfg(feature = "dev-log")]
use std::sync::atomic::Ordering;
use std::{
    sync::{
        Arc,
        atomic::AtomicBool,
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use screen_fix_native_observation::{StaticLease, wake::WakeEvent};

use crate::{
    CaptureError,
    config::ResolvedCaptureConfig,
    devlog::devlog,
    package::diagnostics::{DiagnosticContext, FailureComponent},
    protocol::{QpcFrequency, QpcTick, UtcAnchor},
    session::{
        AdmissionBoundary, PauseReason, SessionCommand, SessionHandle, SessionPhase, SessionResult, SessionStatus, StartupStep,
        fault::{FaultLog, FaultOutcome, FaultReport, PendingFaults},
        hotkey::{ControlNotice, ControlOutcome, HotkeyActivation, HotkeyBindings, RecorderAction},
    },
    util::keep_earlier,
};

use super::{ProbeError, clock, hotkeys::{ControllerInput, NATIVE_TURN}};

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
    pub events: Receiver<MetadataEvent>,
}

// The owner can run one attempt without making its state live as long as the owner.
pub(super) fn prepare_attempt(
    config: ResolvedCaptureConfig,
    keys: [u16; 4],
    wake: Arc<WakeEvent>,
    trigger: Option<HotkeyActivation>,
) -> Result<(SessionHandle, impl FnOnce(&mut ControllerInput) -> Option<HotkeyBindings>), CaptureError> {
    let lease = StaticLease::claim(&RECORDING_OWNED)
        .ok_or_else(|| failure("Start recording", "The previous recording still owns capture or output resources."))?;
    let mut facts = Facts::default();
    let lifecycle = Arc::new(Lifecycle::for_controller(keys, &facts, config.monitors().iter().map(|m| m.id)));
    let (fixture_opening, fixture_openings) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    lifecycle.fixture_opening.set(fixture_opening).map_err(|_| failure("Initialize fixture saves", "Duplicate admission channel"))?;
    let (commands, incoming) = super::pipeline::channel::channel(Default::default());
    #[cfg(feature = "dev-log")]
    commands.classify(&["Pause", "Resume", "Stop"], |command| match command {
        SessionCommand::Pause(_) => 0, SessionCommand::Resume(_) => 1, SessionCommand::Stop => 2,
    });
    let (status, ui_status) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    let initial = facts.status_view();
    status.send(initial.clone());
    let (complete, result) = mpsc::sync_channel(1);
    let (ready, initialized) = mpsc::sync_channel(1);
    let (reports, report_inbox) = super::pipeline::channel::channel(Default::default());
    let (updates, update_inbox) = super::pipeline::channel::channel(Default::default());
    // Each next milestone is emitted by the owner after consuming the previous event.
    let (publication, events) = mpsc::sync_channel(1);
    let lease = Arc::new(lease);
    // Journals, live repair and PNG can queue together. PNG submits Media
    // only after its own launch request has been consumed. The same route
    // carries the metadata owner's finalization milestones afterwards.
    let (start, media_request) = mpsc::sync_channel(3);
    let media = media::MediaOwners::new(media_request, lease.clone());
    let (release, admitted) = mpsc::sync_channel(1);
    let (ready_monitors, inputs) = config.monitors().iter().map(|_| {
        let (ready, receive) = mpsc::sync_channel(1);
        (ready, (receive, None))
    }).unzip();
    let monitors = MonitorStartup { inputs, release: Some(release) };
    let (health_sender, health) = crate::package::journal::capture_health_channel();
    let decision = PublicationDecision { health, monitors: MonitorLaunch { ready: ready_monitors, admitted }, events };
    let endpoint = WorkerSession {
        health: Some(health_sender.clone()),
        launch: Some(start),
        correction: None,
        updates: Some(updates), reports: Some(reports),
        lifecycle: Arc::clone(&lifecycle),
        config: Arc::new(config),
        ready,
        wake: wake.clone(),
    };
    let controller_lifecycle = Arc::clone(&lifecycle);
    let control = Control {
        lifecycle, commands, wake, fixture_openings: fixture_openings.into(),
        opening: Default::default(), next_save: Default::default(),
    };
    let attempt = move |hotkeys: &mut ControllerInput| {
        facts.reports.context_health = Some(health_sender);
        let (_log_scope, log_input) = crate::devlog::begin_attempt();
        let config = endpoint.config.clone();
        let inbox = Inbox { media, monitors, repair_ready: false, publication: Some(publication), manifest_ready: false, activities: Default::default(), source_at: None, coverage: Default::default(), disk: None, video_times: Default::default(), updates: update_inbox, status: status.clone(), last_status: initial, reports: report_inbox, commands: incoming, ready: initialized };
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
        #[cfg(feature = "dev-log")]
        devlog!("stop", "phase=controller_return request={:?} requested={} request_qpc={:?} outcome={:?} ok={} qpc={:?} start_available={}",
            controller_lifecycle.stop_request.get(), controller_lifecycle.stop_requested(),
            controller_lifecycle.stop_request.get().and_then(|(_, tick)| tick.map(|qpc| qpc.0)),
            result.as_ref().ok().map(|message| message.outcome), result.is_ok(), clock::qpc().ok(), !RECORDING_OWNED.load(Ordering::Acquire));
        status.send(final_status);
        #[cfg(feature = "dev-log")]
        devlog!("fifo", "controller_status={:?}", status.counts());
        controller_lifecycle.close_startup_checks();
        controller_lifecycle.pipeline_notify().publish(super::pipeline::Event::Control);
        let pending = hotkeys.retire();
        #[cfg(not(feature = "dev-log"))]
        let _ = complete.try_send(result);
        #[cfg(feature = "dev-log")]
        let sent = complete.try_send(result).is_ok();
        #[cfg(feature = "dev-log")]
        devlog!("stop", "phase=result_sent sent={} qpc={:?} start_available={}", sent, clock::qpc().ok(), !RECORDING_OWNED.load(Ordering::Acquire));
        pending
    };
    Ok((SessionHandle::new(result, control, ui_status), attempt))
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
}

#[derive(Default)]
struct ActivityReports {
    inputs: std::collections::BTreeMap<usize, InputFailure>,
    input_results: std::collections::BTreeMap<(&'static str, crate::protocol::SessionTimeUs), crate::package::diagnostics::ReportOutcome>,
}

impl ActivityReports {
    fn apply(&mut self, events: Vec<ActivityUpdate>, status: &mut SessionStatus) {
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
            }
        }
        if let Some((_, last)) = self.inputs.last_key_value() {
            status.input_unavailable = Some(last.operation);
            status.input_report = self.input_results.get(&(last.operation, last.at)).cloned();
        }
    }

    fn finish(&self, status: &mut SessionStatus) {
        use crate::package::diagnostics::ReportOutcome;
        use crate::session::VideoReport;
        let unavailable = || ReportOutcome::Unavailable { native_code: None };
        if !self.inputs.is_empty() && status.input_report.is_none() {
            status.input_report = Some(unavailable());
        }
        for id in &status.video_unavailable {
            if !status.video_reports.iter().any(|r| r.monitor == *id) {
                status.video_reports.push(VideoReport { monitor: *id, outcome: unavailable() });
            }
        }
    }
}

pub(super) enum Milestone {
    CaptureEnded,
    CleanupFinished,
}

pub(super) enum MetadataEvent {
    Journals(JournalReport),
    Repair(std::io::Result<RepairStart>),
    Package(ReportSnapshot),
    Complete(std::io::Result<()>),
}

pub(in crate::platform::windows) struct JournalReport {
    pub origin: Option<crate::protocol::ClockOrigin>,
    pub limits: PackageLimits,
    pub cutoff: Option<AdmissionBoundary>,
    pub inputs: Vec<InputFailure>,
    pub registration: Option<crate::protocol::ipc::InputRegistration>,
}

impl JournalReport {
    fn from_facts(facts: &Facts, activities: &ActivityReports) -> Self {
        Self {
            limits: PackageLimits::from_facts(facts), registration: facts.status.input_ready,
            origin: facts.bounds.origin.get().copied(), cutoff: facts.bounds.closed,
            inputs: activities.inputs.values().copied().collect(),
        }
    }
}

pub(in crate::platform::windows) struct ReportSnapshot {
    pub omitted_health: u64,
    pub limits: PackageLimits,
    pub faults: FaultOutcome,
    pub clock: Option<crate::package::metadata::AttemptClock>,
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
    fn drain(receive: &mut super::pipeline::channel::Receiver<Self>) -> Option<Self> {
        (0..receive.depth()).map_while(|_| receive.try_recv().ok()).reduce(|earlier, mut later| {
            later.merge(earlier);
            later
        })
    }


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
    repair_ready: bool,
    publication: Option<mpsc::SyncSender<MetadataEvent>>,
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
    commands: super::pipeline::channel::Receiver<SessionCommand>,
    /// The recording worker's readiness.
    ready: Receiver<()>,
}

/// Keep the turn bounded even if another command arrives during a transition.
/// Only remove the next survivor when the controller is ready to handle it.
fn take_user_commands(
    incoming: &mut super::pipeline::channel::Receiver<SessionCommand>,
) -> impl Iterator<Item = SessionCommand> + '_ {
    (0..incoming.depth()).map_while(move |_| incoming.try_recv().ok())
}

impl Facts {
    fn accept_input_prefix(&mut self, cutoff: AdmissionBoundary, notify: &super::pipeline::Notify) {
        if self.bounds.closed == Some(cutoff) && self.pause.prefix.input != Some(cutoff) {
            self.pause.prefix.input = Some(cutoff);
            #[cfg(feature = "dev-log")]
            devlog!("pause_prefix", "receive input cutoff={cutoff:?} qpc={:?}", clock::qpc().ok());
            notify.input_processed(cutoff);
        }
    }
}

impl Inbox {
    #[cfg(feature = "dev-log")]
    fn report_transport(&self) {
        crate::devlog::batch(|batch| {
            devlog!(batch; "fifo", "controller_updates={:?} faults={:?} commands={:?}",
                self.updates.counts(), self.reports.counts(), self.commands.counts());
            for op in self.commands.operation_counts() { devlog!(batch; "fifo", "controller_command={op:?}"); }
        });
    }

    fn receive_updates(&mut self, lifecycle: &Lifecycle, facts: &mut Facts) {
        if let Some(batch) = ControllerUpdates::drain(&mut self.updates) {
            facts.reports.omitted_health = facts.reports.omitted_health.saturating_add(batch.omitted_health);
            if let Some(cutoff) = batch.completed_prefix
                && facts.status.phase == SessionPhase::Stopping && facts.bounds.closed == Some(cutoff) {
                facts.completed_prefix = Some(cutoff);
            }
            if let Some(revision) = batch.repaired && let Some(repair) = &mut facts.repair {
                repair.verified_revision.get_or_insert(revision);
            }
            self.repair_ready |= batch.completed_prefix.is_some();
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
                        #[cfg(feature = "dev-log")]
                        devlog!("pause_prefix", "receive range monitor={:?} cutoff={cut:?} qpc={:?}", range.monitor, clock::qpc().ok());
                    }
                    PauseUpdate::Segment(cut, id, at) if facts.bounds.closed == Some(cut) => {
                        facts.pause.prefix.video.entry(id).or_insert(at);
                        #[cfg(feature = "dev-log")]
                        devlog!("pause_prefix", "receive segment monitor={id:?} cutoff={cut:?} qpc={:?}", clock::qpc().ok());
                    }
                    PauseUpdate::Finished(cut, producer) if facts.bounds.closed == Some(cut)
                        && facts.status.phase == SessionPhase::Paused => {
                        facts.pause.prefix.finished.insert(producer);
                        #[cfg(feature = "dev-log")]
                        devlog!("pause_prefix", "receive finished producer={producer:?} cutoff={cut:?} qpc={:?}", clock::qpc().ok());
                    }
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

    fn receive_faults(&mut self, lifecycle: &Lifecycle, facts: &mut Facts, milestone: Option<Milestone>) {
        let batch = (0..self.reports.depth()).map_while(|_| self.reports.try_recv().ok())
            .reduce(|earlier, mut later| { later.merge(earlier); later });
        source::receive_source_failure(lifecycle, facts);
        facts.receive_first_attempt();
        if let Some(mut batch) = batch {
            for report in batch.reports.drain(..) { facts.record_fault(report); }
            batch.finish(&mut facts.reports.faults);
        }
        if std::mem::take(&mut self.repair_ready) && let Some(events) = &self.publication {
            let decision = lifecycle.begin_repair(facts).map(|()| RepairStart {
                clock: facts.attempt_clock(), limits: PackageLimits::from_facts(facts),
            });
            let _ = events.try_send(MetadataEvent::Repair(decision));
        }
        if std::mem::take(&mut self.manifest_ready) && let Some(publication) = self.publication.take() {
            let decision = lifecycle.authorize_complete_publication(facts);
            #[cfg(feature = "dev-log")]
            devlog!("stop", "phase=authorize_complete ok={} revision={:?} qpc={:?}",
                decision.is_ok(), facts.repair.as_ref().and_then(|repair| repair.verified_revision), clock::qpc().ok());
            let _ = publication.try_send(MetadataEvent::Complete(decision));
        }
        match (milestone, &self.publication) {
            (Some(Milestone::CaptureEnded), Some(events)) => {
                // Input and capture have ended. The controller produces suspend health
                // only during Pause. Context still drains its existing input.
                facts.reports.context_health.take();
                let _ = events.try_send(MetadataEvent::Journals(JournalReport::from_facts(facts, &self.activities)));
            }
            (Some(Milestone::CleanupFinished), Some(events)) => {
                self.activities.finish(&mut facts.status);
                let _ = events.try_send(MetadataEvent::Package(ReportSnapshot {
                    omitted_health: facts.reports.omitted_health,
                    limits: PackageLimits::from_facts(facts),
                    faults: facts.reports.faults.outcome(), clock: facts.attempt_clock(),
                    input_report: facts.status.input_report.clone(), video_reports: facts.status.video_reports.clone(),
                    source: source::source_evidence(facts),
                }));
            }
            _ => {}
        }
    }
}

fn overdue_hotkeys(elapsed: AwakeElapsed) -> bool {
    matches!(elapsed, AwakeElapsed::Known(gap) if gap > HOTKEY_PROGRESS_GAP)
}

#[cfg(test)]
#[test]
fn hotkey_gaps_only_cover_known_awake_time_above_the_limit() {
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000).unwrap());
    let last = AwakeMark { qpc: QpcTick(10), suspends: 0 };
    let awake = SuspendMarks::default();
    for (delta, overdue) in [(50, false), (200, false), (250, false), (251, true)] {
        assert_eq!(overdue_hotkeys(awake.since(last, QpcTick(10 + delta), frequency)), overdue);
    }
    let mut slept = SuspendMarks { sequence: 1, suspend: Some(QpcTick(20)), resume: Some(QpcTick(1020)) };
    assert!(!overdue_hotkeys(slept.since(last, QpcTick(1260), frequency)));
    assert!(overdue_hotkeys(slept.since(last, QpcTick(1261), frequency)));
    slept.resume = None;
    assert!(!overdue_hotkeys(slept.since(last, QpcTick(1261), frequency)));
}

fn wait_for_events(input: &ControllerInput, wait: Duration) -> Result<(), CaptureError> {
    let millis = wait.as_nanos().div_ceil(1_000_000).min(u128::from(u32::MAX - 1)) as u32;
    input.wake.wait_messages(millis).map_err(|error|
        CaptureError::owned(FailureComponent::Controller, "Wait for controller events", error.raw_os_error(), error.to_string()))
}

fn run(
    lifecycle: &Lifecycle,
    facts: &mut Facts,
    mut inbox: Inbox,
    endpoint: WorkerSession,
    hotkeys: &mut ControllerInput,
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
    let (mut controls, receive) = facts::ControlSender::channel();
    if let Some(activation) = trigger {
        controls.publish(Some(ControlNotice { activation, outcome: ControlOutcome::StartRequested }), None)?;
    }
    let mut worker = MetadataWorker::spawn(endpoint, receive, decision, lease, log_input)?;
    let result = Controller {
        lifecycle, facts, session: &session, hotkeys: &mut *hotkeys, environment: &environment, notifications_ready, frequency,
        controls: &mut controls, hotkey_before: None, countdown: None, countdown_wait: None, admission_reply: None, pause_finished: None, disk_resume: None, disk_sample: None, subscribed: false,
    }.coordinate(&mut inbox, &mut worker);
    inbox.receive_updates(lifecycle, facts);
    inbox.receive_faults(lifecycle, facts, None);
    if let Err(error) = &result {
        devlog!("session", "controller failed: operation={:?} message={:?}", error.operation(), error.to_string());
        facts.record_fault(FaultReport::attempt(error));
        // A failed controller still closes admission and releases startup
        // waiters. A failed QPC sample may prevent a certified prefix.
        lifecycle.latch_stop("controller failure");
        if let Err(loss) = controls.publish(None, None) {
            facts.record_fault(FaultReport::attempt(&loss));
        }
        let _ = transitions::stop(lifecycle, facts, &environment);
    }
    inbox.monitors.poll(true);
    #[cfg(feature = "dev-log")]
    devlog!("stop", "phase=wait_metadata qpc={:?}", clock::qpc().ok());
    while !worker.finished() {
        let milestone = inbox.media.service(&session, facts.reports.context_health.is_some());
        inbox.receive_updates(lifecycle, facts);
        inbox.receive_faults(lifecycle, facts, milestone);
        let (remaining, release_session_end_wait) = {
            lifecycle.apply_session_end_deadlines(facts);
            let remaining = facts.finalization_deadline().map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|| if facts.repair.is_some() { CONTROL_WAIT } else { Duration::ZERO });
            if remaining.is_zero() && facts.complete_publication != CompletePublication::Authorized {
                if worker.finished() {
                    break;
                }
                #[cfg(feature = "dev-log")]
                inbox.report_transport();
                #[cfg(feature = "dev-log")]
                devlog!("stop", "phase=metadata_timeout qpc={:?} start_available={}", clock::qpc().ok(), !RECORDING_OWNED.load(Ordering::Acquire));
                facts.complete_publication = CompletePublication::Expired;
                // The retained primary cause is never replaced by the deadline (§6.2 rule 2).
                let timeout = failure("Finish recording",
                    "The recording could not finish before its deadline. An active owner may still hold capture or output resources.");
                facts.record_fault(FaultReport::attempt(&timeout));
                return Err(retained_cause(&facts.reports.faults, timeout));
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
        let mut remaining = NATIVE_TURN;
        while remaining > 0 {
            match hotkeys.next(&mut remaining) {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    facts.record_fault(FaultReport::attempt(&error));
                    break;
                }
            }
        }
        wait_for_events(hotkeys, wait)?;
    }
    #[cfg(feature = "dev-log")]
    devlog!("stop", "phase=metadata_join_begin qpc={:?}", clock::qpc().ok());
    let worker_result = worker.join();
    #[cfg(feature = "dev-log")]
    devlog!("stop", "phase=metadata_join_end qpc={:?} ok={}", clock::qpc().ok(), worker_result.is_ok());
    inbox.receive_updates(lifecycle, facts);
    inbox.receive_faults(lifecycle, facts, None);
    #[cfg(feature = "dev-log")]
    inbox.report_transport();
    let reconcile = |result: Result<SessionResult, CaptureError>| {
        let (Some(first), remaining) = facts.reports.faults.attempt_causes() else { return result };
        let mut error = match result {
            Ok(_) => first,
            Err(error) => error.with_first_attempt(first),
        };
        for additional in remaining {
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
            Ok(_) => retained_cause(&facts.reports.faults, late),
        });
    }
    let message = worker_result?;
    if let Some(cutoff) = facts.bounds.closed
        && acknowledged != Some(cutoff) && facts.completed_prefix != Some(cutoff)
    {
        let unfinished = failure("Finish recording", "The recording worker did not finish the admitted producer prefixes.");
        facts.record_fault(FaultReport::attempt(&unfinished));
        return Err(retained_cause(&facts.reports.faults, unfinished));
    }
    Ok(message)
}

/// The primary cause with every other retained cause attached for diagnostics.
fn retained_cause(log: &FaultLog, fallback: CaptureError) -> CaptureError {
    let (error, additional) = log.attempt_causes();
    additional.fold(error.unwrap_or(fallback), CaptureError::with_additional_failure)
}

/// The controller loop and the state its steps share. The pause reasons are
/// lifecycle facts (`PauseFacts::reasons`); only `set_pause` changes them.
struct Controller<'a> {
    facts: &'a mut Facts,
    lifecycle: &'a Lifecycle,
    session: &'a WorkerSession,
    hotkeys: &'a mut ControllerInput,
    /// Last completed native drain, including its suspend sequence.
    hotkey_before: Option<AwakeMark>,
    controls: &'a mut facts::ControlSender,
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
            inbox.receive_faults(lifecycle, self.facts, None);
            if lifecycle.session_ending() {
                lifecycle.latch_stop("session end");
            }
            if self.hotkeys.closed() { lifecycle.latch_stop("interface closed"); }
            let finished = worker.finished();
            if !finished { self.route_hotkeys()?; }
            if let Some(milestone) = inbox.media.service(self.session, self.facts.reports.context_health.is_some()) {
                // A failed startup can reach finalization before the Stop loop.
                inbox.receive_updates(lifecycle, self.facts);
                inbox.receive_faults(lifecycle, self.facts, Some(milestone));
            }
            inbox.monitors.poll(lifecycle.closing());
            if lifecycle.stop_requested() || finished {
                self.end_wait(lifecycle.stop_requested());
                devlog!("session", "stopping: stop_requested={}", lifecycle.stop_requested());
                self.controls.publish(None, None)?;
                transitions::stop(lifecycle, self.facts, self.environment)?;
                if let Some(&failure) = lifecycle.first_source_failure.get() {
                    return Err(CaptureError::elevated(failure));
                }
                return Ok(self.pause_finished);
            }
            let _ = lifecycle.controller_progress.0.force_push(controller_qpc()?);
            self.watch_notifications()?;
            self.track_environment()?;
            if self.subscribed && self.countdown.is_none() && inbox.ready.try_recv().is_ok() {
                self.facts.status.startup = StartupStep::Ready;
                self.countdown = Some(controller_qpc()?);
            }
            for command in take_user_commands(&mut inbox.commands) {
                if lifecycle.closing() {
                    break;
                }
                self.user_command(command)?;
            }
            if lifecycle.closing() {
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
            wait_for_events(self.hotkeys, wait)?;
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
            if let Some(deadline) = state.suspend {
                let facts = &mut *self.facts;
                if !facts.pause.reasons.contains(&PauseReason::Sleep)
                    && matches!(facts.status.phase, SessionPhase::Recording | SessionPhase::Paused)
                {
                    facts.pause.suspend.watch_segments = true;
                    keep_earlier(&mut facts.pause.suspend.cleanup, SuspendMarks::cleanup_deadline(state.observed, deadline));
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
        let lifecycle = self.lifecycle;
        let detected_at = controller_qpc()?;
        let marks = lifecycle.environment.power.controller.receive(&mut self.facts.clock.power);
        if let Some(previous) = self.hotkey_before
            && overdue_hotkeys(marks.since(previous, detected_at, self.frequency))
        {
            self.controls.stall(previous.qpc, detected_at);
            // A partial turn cannot certify a new bound or report this same gap twice.
            self.hotkey_before = None;
        }
        let mut remaining = NATIVE_TURN;
        while remaining > 0 {
            let activation = match self.hotkeys.next(&mut remaining) {
                Ok(Some(activation)) => activation,
                Ok(None) => {
                    if remaining > 0 {
                        self.hotkey_before = Some(AwakeMark { qpc: detected_at, suspends: marks.sequence });
                        if !lifecycle.closing() && self.facts.bounds.origin.get().is_some() {
                            self.controls.publish(None, Some(detected_at))?;
                        }
                    }
                    break;
                }
                Err(error) => {
                    self.facts.status.hotkeys_unavailable = true;
                    return Err(error);
                }
            };
            let outcome = if lifecycle.stop_requested() {
                ControlOutcome::AlreadyStopping
            } else if lifecycle.session_ending() {
                // WM_ENDSESSION may have arrived while dispatching this turn.
                lifecycle.latch_stop("session end");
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
                        if lifecycle.latch_stop("stop hotkey") { ControlOutcome::StopRequested }
                        else { ControlOutcome::AlreadyStopping }
                    }
                }
            };
            self.controls.publish(Some(ControlNotice { activation, outcome }), None)?;
            self.facts.status.last_hotkey = Some(outcome);
            if lifecycle.stop_requested() { break; }
        }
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
