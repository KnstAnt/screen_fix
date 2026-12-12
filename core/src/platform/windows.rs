// Timed closures preserve early-return/error semantics in both feature modes.
macro_rules! trace_result {
    ($stage:ident, $id:expr, $body:block) => {{
        #[cfg(feature = "dev-log")]
        let mut trace = $crate::platform::windows::video_diagnostics::owner_span(
            $crate::platform::windows::video_diagnostics::Stage::$stage, $id);
        let result = (|| $body)();
        #[cfg(feature = "dev-log")]
        trace.outcome(if result.is_ok() { 1 } else { 2 });
        result
    }};
}
pub(super) use trace_result;

mod display;
pub(crate) mod ui_window;
mod os;
pub(crate) mod preflight;
mod hdr;
mod monitor;
mod native;
mod pixels;
mod readback;
mod readback_selection;
mod still_time;
mod still_png;
mod still_rows;
mod stills;
mod wgc;
mod gpu;
mod gpu_completion;
mod pipeline;
#[cfg(test)]
mod event_api_tests;
#[cfg(test)]
mod diagnostic_tests;
#[cfg(feature = "dev-log")]
mod video_diagnostics;
#[cfg(feature = "dev-log")]
mod gpu_diagnostics;
mod h264;
mod slots;
mod video;
mod repair_video;
mod live_repair;
mod repair;
mod encode;
mod encoder;
mod mp4;
pub(crate) use mp4::verify_segment_decoding;
mod mf;
mod input;
pub(crate) use input::on_input_desktop;
mod input_helper;
pub(crate) mod elevated;
pub(crate) mod hotkeys;
mod context;
mod clipboard;
pub(crate) mod clock;
pub(crate) mod controller;

use std::{collections::BTreeMap, fmt, sync::mpsc};

use screen_fix_native_observation::com::ComApartment;

use crate::{
    CaptureError,
    package::{
        ArtifactKind,
        diagnostics::{DiagnosticContext, DiagnosticSnapshot, FailureComponent, ReportOutcome},
        finalize::{FinalRows, InputLoss},
        journal::{JournalError, JournalGroup, JournalIngress, JournalLimits, JournalOwner, JournalStep, StreamSummary},
        metadata::{AttemptFaults, AttemptLayout, CaptureDisposition, ImageFile, MetadataOwner, MonitorCapture, MonitorVideo, PackageError, PngCounters, UndeliveredFrames},
    },
    protocol::{MonitorId, StreamId},
    session::{AdmissionBoundary, DiskPreflight, SessionOutcome, SessionResult, StartupStep, fault::FaultReport},
};

use controller::{InputFailure, MAX_INPUT_FAILURES, VideoFailure, WorkerSession, disk};

use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
            },
            Dxgi::IDXGIAdapter1,
        },
        System::Com::COINIT_MULTITHREADED,
    },
    core::{self, Interface},
};

/// A failure that its callers handle by kind rather than by its stage text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProbeKind {
    #[default]
    Other,
    /// A WGC pool or session setup call whose rejection may be format evidence.
    CaptureSetup,
    /// The frames merge owner stopped taking rows.
    FramesLaneClosed,
    /// The video frames staging exceeded its bound.
    StagingOverflow,
    /// An admission change interrupted the encoder self-check.
    ProbeInterrupted,
    /// The startup encoder probe found a B-frame.
    BFrameFound,
    /// A probe could not release its transform; another activation is unsafe.
    EncoderReleaseFailed,
    /// Enumeration cannot supply another output type for this configuration.
    EncoderTypesUnavailable,
    /// The elevated video prefix was revoked before publication.
    Revoked,
    /// The MP4 publication deadline expired.
    PublicationDeadline,
    /// The Media Foundation system modules could not be loaded.
    MediaFoundationMissing,
}

pub(crate) struct ProbeError {
    stage: &'static str,
    kind: ProbeKind,
    source: Option<core::Error>,
    journal: Option<JournalError>,
    io: Option<crate::package::diagnostics::cause::IoFailure>,
    retained_cause: Option<crate::error::CaptureCause>,
    raw_input_registration: Option<crate::protocol::ipc::RawInputRegistrationMismatch>,
    /// The owner that first attributed the error at its boundary.
    owner: Option<FailureComponent>,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(cause) = &self.retained_cause {
            return f.write_str(&cause.message);
        }
        if let Some(journal) = &self.journal {
            return fmt::Display::fmt(journal, f);
        }
        f.write_str(self.stage)?;
        if let Some(source) = &self.source {
            write!(f, " ({:#010x}): {source}", source.code().0 as u32)?;
        }
        if let Some(detail) = &self.io {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl ProbeError {
    /// A failure at `stage` with no native source, owner or journal error.
    fn new(stage: &'static str) -> Self {
        Self { stage, kind: ProbeKind::Other, source: None, journal: None, io: None, retained_cause: None, raw_input_registration: None, owner: None }
    }

    fn with_source(mut self, source: Option<core::Error>) -> Self {
        self.source = source;
        self
    }

    fn with_raw_input_registration(mut self, mismatch: Option<crate::protocol::ipc::RawInputRegistrationMismatch>) -> Self {
        self.raw_input_registration = mismatch;
        self
    }

    pub(crate) fn with_kind(mut self, kind: ProbeKind) -> Self {
        self.kind = kind;
        self
    }

    pub(crate) fn kind(&self) -> ProbeKind {
        self.kind
    }

    /// Attribute the error to the owner whose boundary it crosses first. A
    /// deeper owner's attribution is kept.
    pub(crate) fn owned_by(mut self, owner: FailureComponent) -> Self {
        self.owner.get_or_insert(owner);
        self
    }

    /// The error of the owner at this boundary, unless a deeper owner attributed it.
    pub(crate) fn to_error(&self, owner: FailureComponent) -> CaptureError {
        if let Some(cause) = &self.retained_cause {
            return CaptureError::from(cause.clone());
        }
        if let Some(journal) = &self.journal {
            return CaptureError::journal(self.stage, journal);
        }
        let code = self.source.as_ref().map(|source| source.code().0);
        let remedy = (self.kind == ProbeKind::MediaFoundationMissing).then_some(crate::Remedy::InstallMediaFeaturePack);
        let mut error = CaptureError::owned(self.owner.unwrap_or(owner), self.stage, code, self.to_string())
            .with_raw_input_registration(self.raw_input_registration)
            .with_remedy(remedy);
        if let Some(detail) = self.io { error = error.with_io(detail); }
        error
    }
}

/// A timestamp outside the recording time range.
impl From<crate::protocol::ClockRangeError> for ProbeError {
    fn from(_: crate::protocol::ClockRangeError) -> Self {
        Self::new("A timestamp is outside the supported recording time range")
    }
}

/// A package journal failure, attributed to the journal owner.
impl From<JournalError> for ProbeError {
    fn from(error: JournalError) -> Self {
        let stage = journal_operation(error.step);
        Self { journal: Some(error), ..Self::new(stage) }.owned_by(FailureComponent::Journal)
    }
}

fn stage<T>(result: core::Result<T>, name: &'static str) -> Result<T, ProbeError> {
    result.map_err(|source| ProbeError::new(name).with_source(Some(source)))
}

/// The short form of `ProbeError::new` used across the capture backend.
pub(crate) fn unavailable(stage: &'static str) -> ProbeError {
    ProbeError::new(stage)
}

/// Preserve typed technical facts; arbitrary custom/serde Display may contain
/// captured journal values. Native errors keep the existing HRESULT mapping.
fn io_error(stage: &'static str, error: std::io::Error) -> ProbeError {
    let retained_cause = error.get_ref().and_then(|source| source.downcast_ref::<CaptureError>())
        .map(|capture| capture.cause().clone());
    let source = error.raw_os_error().map(|code| core::Error::new(core::HRESULT::from_win32(code as u32), error.to_string()));
    ProbeError { io: Some(crate::package::diagnostics::cause::IoFailure::from_io(error)), retained_cause,
        ..ProbeError::new(stage).with_source(source) }
}

/// A NUL-terminated UTF-16 copy of `value` for a wide Win32 parameter.
pub(crate) fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.as_ref().encode_wide().chain([0]).collect()
}

/// Write-through `MoveFileExW`. Without `replace` an existing destination
/// fails the move, so a same-directory move publishes a new file only once.
pub(crate) fn move_file(source: &std::path::Path, destination: &std::path::Path, replace: bool) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let flags = if replace { MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH } else { MOVEFILE_WRITE_THROUGH };
    let (source, destination) = (wide(source), wide(destination));
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// COM in the multithreaded apartment on the current thread until drop.
fn com_apartment() -> Result<ComApartment, ProbeError> {
    stage(ComApartment::initialize(COINIT_MULTITHREADED), "Initialize COM")
}

fn record_attempt(worker: &WorkerSession, controls: controller::ControlInbox, decision: controller::PublicationDecision, log_input: crate::devlog::LogInput) -> Result<SessionResult, CaptureError> {
    let cancelled = || Ok(SessionResult { outcome: SessionOutcome::Cancelled, message: "Recording cancelled before capture started.".into() });
    if worker.stop_requested() {
        return cancelled();
    }
    let windows = os::check()?;
    worker.windows_evidence(windows.clone());
    if worker.stop_requested() {
        return cancelled();
    }
    worker.startup_step(StartupStep::ApprovedApplication);
    preflight::validate_approved_list(worker.config())?;
    worker.window_coverage(preflight::window_coverage(worker.config()));
    if worker.stop_requested() {
        return cancelled();
    }
    worker.startup_step(StartupStep::OutputSpace);
    let (disk, preflight) = disk::Sampler::start(worker)?;
    if worker.stop_requested() {
        return cancelled();
    }
    record_with_disk(worker, preflight, disk, windows, controls, decision, log_input)
}

fn record_with_disk(worker: &WorkerSession, preflight: DiskPreflight, disk: disk::Sampler, windows: crate::platform::WindowsEvidence, controls: controller::ControlInbox, decision: controller::PublicationDecision, log_input: crate::devlog::LogInput) -> Result<SessionResult, CaptureError> {
    let metadata = MetadataOwner::create(worker.config(), preflight, windows, log_input).map_err(package_error)?;
    let layout = metadata.layout().clone();
    let (finish_png, correction_done) = mpsc::channel();
    let (png_alive, png_exit) = mpsc::channel::<()>();
    worker.bind_correction_input(controller::CorrectionOwner::Final);
    let mut result = record_package(worker, disk, metadata, &layout, png_alive, finish_png, correction_done, controls, decision);
    let _ = png_exit.recv();
    for (name, operation) in [
        ("raw/approval_native.jsonl", "Remove native approval journal"),
        ("raw/image_provenance.jsonl", "Remove image provenance journal"),
    ] {
        if let Err(error) = repair::remove_file_if_present(&layout.root().join(name)) {
            let error = io_error(operation, error).to_error(FailureComponent::Journal);
            result = Err(match result {
                Err(first) => first.with_additional_failure(error.failure()),
                Ok(_) => error,
            });
        }
    }
    result
}

fn record_package(worker: &WorkerSession, disk: disk::Sampler, mut metadata: MetadataOwner,
    layout: &AttemptLayout, png_alive: mpsc::Sender<()>, finish_png: mpsc::Sender<()>,
    correction_done: mpsc::Receiver<()>, controls: controller::ControlInbox, decision: controller::PublicationDecision) -> Result<SessionResult, CaptureError> {
    let mut endpoint = worker.clone();
    let (send_attempt, attempts) = mpsc::sync_channel(crate::package::metadata::EncoderNegotiation::MAX_ATTEMPTS);
    let omitted_attempts = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    endpoint.encoder_history = Some((send_attempt, omitted_attempts.clone()));
    let worker = &endpoint;
    let config = worker.config();
    let mut diagnostics = DiagnosticContext::for_config(config);
    diagnostics.attempt = Some(layout.id().clone());
    let mut owners = Vec::new();
    let mut foreground = None;
    let mut approval_evidence = None;
    let mut live_correction = None;
    let output: Result<RecordedVideo, CaptureError> = (|| {
        let mut journals = JournalGroup::default();
        let mut stream = |id, health| {
            let (ingress, owner) = spawn_journal(&mut journals, worker, id, layout.path(ArtifactKind::Journal(id)), JournalLimits::for_stream(id), health);
            owners.push((id, owner));
            Ok::<_, CaptureError>(ingress)
        };
        let input = stream(StreamId::Input, None)?;
        let context = stream(StreamId::Context, Some(decision.health))?;
        let stills = stream(StreamId::Stills, None)?;
        let observer_qpc = clock::qpc().map_err(|error| error.to_error(FailureComponent::Context))?;
        let frequency = clock::frequency().map_err(|error| error.to_error(FailureComponent::Context))?;
        let evidence_worker = worker.clone();
        let evidence = crate::package::revocation::journal::Owner::in_group(&mut journals,
            layout.root().join("raw/approval_native.jsonl"), move |error| {
                evidence_worker.report_fault(FaultReport::attempt(&CaptureError::journal(journal_operation(error.step), error)));
            });
        let frames = video::Frames::spawn(worker, layout.path(ArtifactKind::Journal(StreamId::Frames)), journals)
            .map_err(|error| error.to_error(FailureComponent::Journal))?;
        let frame_policy = context::FramePolicy::with_evidence(worker.pipeline_notify(),
            crate::package::revocation::raw::Capture { observer_qpc, frequency, recorder: evidence.recorder() });
        let recorder = evidence.recorder();
        approval_evidence = Some(evidence);
        let live = live_repair::Owner::start(layout.root(), worker, recorder, &frame_policy, frames.corrections.clone(), frames.commands.clone())
            .map_err(|error| io_error("Start live recording correction", error).to_error(FailureComponent::Video))?;
        worker.register_repair_epochs(live.epochs.clone()).map_err(|error| error.to_error(FailureComponent::Video))?;
        if !frame_policy.attach_live(live.handle()) {
            return Err(unavailable("Live correction was attached twice").to_error(FailureComponent::Video));
        }
        live_correction = Some(live);
        let buffer_wake = std::sync::Arc::new(pipeline::Wake::for_messages(worker.buffer_endpoint()
            .map_err(|error| error.to_error(FailureComponent::Context))?.wake.clone()));
        let (survey, topology, buffer_topology) = display::topology::SurveyOwner::connect(
            worker.config().monitors().iter().map(|monitor| monitor.id), worker.pipeline_notify(), buffer_wake);
        let media = worker.config().monitors().iter().map(|monitor| {
            frame_policy.connect_monitor(monitor.id)
                .ok_or_else(|| unavailable("Connect the monitor policy channels").to_error(FailureComponent::Video))
        }).collect::<Result<Vec<_>, _>>()?;
        let (png, lanes, mut still_worker) = still_png::Worker::new(worker.config().monitors().len() + 1);
        still_worker.attach_live(&frame_policy).map_err(|error| error.to_error(FailureComponent::Video))?;
        #[cfg(test)]
        let fixture = frame_policy.clone();
        let (observer, inbox, buffer, buffer_input) = context::Foreground::start(frame_policy, worker, survey)
            .map_err(|error| error.to_error(FailureComponent::Context))?;
        foreground = Some(observer);
        record(worker, layout, input, context, frames, stills, #[cfg(test)] &fixture, media, (png, lanes, still_worker), inbox, buffer, buffer_input, controls, topology, buffer_topology, disk, png_alive, correction_done, decision.monitors)
            .map_err(|error| error.to_error(FailureComponent::Controller))
    })();

    // Every attempt failure found here joins the controller's fault log, which
    // retains the first cause (§6.2 rule 2) and decides the attempt outcome.
    let report = |error: &CaptureError| report_attempt(worker, error);
    let recorded = output.unwrap_or_else(|error| {
        report(&error);
        RecordedVideo::default()
    });
    let RecordedVideo {
        mut video, mut png, png_withdrawals, images, cursors, input: mut producer_prefix, failure, required_finalization_failure, undelivered_frames,
        monitor_capture, monitor_epochs, frames_summary,
    } = recorded;
    if let Some(error) = failure {
        report(&error.to_error(FailureComponent::Controller));
    }
    // On disconnection the first fault is already latched. Drain the
    // journals and clean up local owners even without a controller report.
    let (mut limits, inputs) = match worker.report_snapshot() {
        Ok(reports) => {
            if let Some(prefix) = &producer_prefix
                && prefix.cutoff != reports.clock.as_ref().and_then(|clock| clock.last_admitted_boundary)
            {
                report(&unavailable("The input producer closed at a different boundary from the controller").to_error(FailureComponent::Controller));
            }
            diagnostics.input_registration = reports.registration;
            (reports.limits, reports.inputs)
        }
        Err(_) => (controller::PackageLimits::default(), Vec::new()),
    };
    let mut rows = input_final_rows(worker, inputs, producer_prefix.as_mut());
    // Reported before the context journal closes, so that a finalization
    // failure as the primary cause has its `attempt_failure` health row.
    if let Some(operation) = required_finalization_failure {
        report(&unavailable(operation).to_error(FailureComponent::Video));
    }
    let mut streams = BTreeMap::new();
    if let Some(summary) = frames_summary { streams.insert(StreamId::Frames, summary); }
    let context_owner = close_journals(worker, owners, &mut rows, &mut streams);
    let (context_failure, omitted_health) = match worker.close_context_health() {
        Ok(snapshot) => (snapshot.faults.error, snapshot.omitted_health),
        Err(error) => (Some(error), 0),
    };
    if let Some(owner) = context_owner {
        close_context(worker, owner, rows, &mut streams, context_failure);
    }
    metadata.set_input_capture(
        producer_prefix.as_mut().and_then(|prefix| prefix.capture.take()), diagnostics.input_registration,
    );
    metadata.set_image_inventory(images, cursors);
    if !worker.attempt_failed() && let Some(prefix) = producer_prefix {
        verify_prefixes(worker, &prefix, &streams, &video);
    }
    metadata.set_monitor_capture(monitor_capture.clone(), monitor_epochs.clone());
    if worker.started() && !worker.attempt_failed() {
        if let Err(error) = repair::finish_recording(worker, &decision.repair, &mut limits, &mut metadata, &mut video, &mut streams, &mut png, png_withdrawals, &mut foreground, &mut approval_evidence, &mut live_correction) {
            if let Some(cause) = error.get_ref().and_then(|cause| cause.downcast_ref::<CaptureError>()) {
                report(cause);
            } else {
                report(&io_error("Repair recording against accepted foreground events", error).to_error(FailureComponent::Video));
            }
        }
    }
    // The input owner and all image/codec owners have ended. Keep foreground
    // delivery alive until this final observation boundary, independently of
    // Context's clipboard/UIA/cursor lifetime.
    if let Some(observer) = &mut foreground && let Err(error) = observer.finish() {
        report(&error.to_error(FailureComponent::Context));
    }
    if let Some(owner) = approval_evidence {
        let validated = owner.seal().and_then(|sealed| {
            if let Some(origin) = worker.attempt_origin() {
                sealed.validate_native(origin, || {
                    let deadline = worker.package_deadline(&limits);
                    if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                        Err(crate::package::diagnostics::cause::technical_error(std::io::ErrorKind::Other, "The foreground evidence finalization deadline expired"))
                    } else { Ok(()) }
                })?;
            }
            Ok(())
        });
        if let Err(error) = validated {
            report(&io_error("Seal accepted foreground evidence", error).to_error(FailureComponent::Journal));
        }
    }
    // On the failed path final repair was skipped. End the existing live
    // owner too: its Drop cancels and joins; a logical deadline is not proof
    // that a codec/file owner has exited. Final orphan cleanup follows below.
    drop(live_correction.take());
    drop(finish_png);
    if let Err(error) = metadata.remove_unused_stills(streams.get(&StreamId::Stills), &|| {
        if worker.still_cleanup_deadline(&limits).is_some_and(|limit| std::time::Instant::now() >= limit) {
            return Err(crate::package::diagnostics::cause::technical_error(std::io::ErrorKind::TimedOut,
                "The forced still cleanup deadline expired"));
        }
        Ok(())
    }) {
        report(&io_error("Clean unreferenced still images", error).to_error(FailureComponent::Stills));
    } else if let Some(png) = &mut png {
        png.unreferenced_images = 0;
    }
    diagnostics.streams = streams.clone();
    diagnostics.capture = monitor_capture.iter().map(|mode| (mode.geometry.id.monitor, mode.counters.clone())).collect();
    diagnostics.video = video.iter().map(|monitor| (monitor.monitor, monitor.counters.clone())).collect();
    diagnostics.png = png.clone();
    diagnostics.session_time_us = worker.session_time();
    let snapshot = match worker.report_snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return Err(error.with_context(diagnostics)),
    };
    let input_lost = !snapshot.inputs.is_empty();
    let faults = snapshot.faults;
    diagnostics.additional_failures.extend(faults.additional);
    diagnostics.omitted_fault_reports = faults.omitted;
    let failure = faults.error;
    let failed_step = failure.as_ref().map(|error| error.operation());
    let frame_count = video.iter().map(|monitor| monitor.encoded).sum::<u64>();
    let unavailable_video = config.monitors().iter().filter(|selection| {
        !video.iter().any(|monitor| monitor.monitor == selection.id && monitor.usable())
    }).count();
    diagnostics.source_evidence = snapshot.source;
    metadata.set_source_evidence(diagnostics.source_evidence.clone());
    metadata.set_monitor_capture(monitor_capture, monitor_epochs);
    metadata.set_clock(snapshot.clock);
    metadata.set_png(png);
    let mut history = crate::package::metadata::EncoderNegotiation::default();
    for entry in attempts.try_iter() { history.push(entry.monitor, entry.attempt); }
    history.omitted = omitted_attempts.load(std::sync::atomic::Ordering::Relaxed);
    metadata.set_encoder_negotiation(history);
    let publication = metadata.prepare_recording(
        AttemptFaults { failed_step, activity_losses: faults.activity_losses, omitted_health, undelivered_frames }, streams, video,
        || worker.package_deadline(&snapshot.limits),
    ).and_then(|prepared| prepared.publish(|| {
            worker.manifest_ready();
            decision.complete.recv().map_err(|_| crate::package::diagnostics::cause::technical_error(
                std::io::ErrorKind::BrokenPipe, "The controller closed before deciding Complete publication"))?
        })).map_err(package_error);
    if let Some(mut error) = failure {
        let saved = matches!(&publication, Ok(CaptureDisposition::Failed));
        diagnostics.failed_manifest_published = Some(saved);
        if let Err(publication_error) = publication {
            diagnostics.additional_failures.push(publication_error.failure());
        }
        // Any admitted attempt, standard or elevated, reports its package as
        // an admitted failure rather than as a start error (M1-01).
        if worker.started() || error.source_failure().is_some_and(|source| source.admitted) {
            error = error.with_retained_recording(layout.root().to_owned(), frame_count, saved);
        }
        return Err(error.with_context(diagnostics));
    }
    let outcome = match publication {
        Ok(outcome) => outcome,
        Err(error) => {
            report(&error);
            return Err(error.with_context(diagnostics));
        }
    };
    let message = completion_message(worker, outcome, layout, frame_count, unavailable_video, &diagnostics, &snapshot.video_reports, input_lost, snapshot.input_report.as_ref())?;
    let outcome = match outcome {
        CaptureDisposition::Recorded => SessionOutcome::Complete,
        CaptureDisposition::StoppedBeforeFirstFrame if !worker.started() => SessionOutcome::Cancelled,
        _ => SessionOutcome::Incomplete,
    };
    Ok(SessionResult { outcome, message })
}

/// Report an attempt failure to the controller's fault log.
fn report_attempt(worker: &WorkerSession, error: &CaptureError) {
    worker.report_fault(FaultReport::attempt(error));
}

/// The final rows of the input activity losses (INP-13): each loss's health
/// row joins the final context rows and its blind interval the final input
/// rows. The first blind interval also marks the admitted input capture.
fn input_final_rows(worker: &WorkerSession, inputs: Vec<InputFailure>, mut prefix: Option<&mut input::InputPrefix>) -> FinalRows {
    let cutoff = prefix.as_ref().and_then(|prefix| prefix.cutoff);
    let losses: Vec<_> = inputs.into_iter().map(|input| {
        worker.update_standard_evidence(|evidence| { evidence.blind_reason.get_or_insert(input.reason); });
        let end_t_us = cutoff.map(|boundary| boundary.time).or_else(|| worker.session_time()).unwrap_or(input.at);
        InputLoss { failure: input.failure, at: input.at, first_missing: input.first_missing, end_t_us, reason: input.reason }
    }).collect();
    let rows = FinalRows::collect(losses);
    if let Some(blind) = rows.first_blind()
        && let Some(capture) = prefix.as_mut().and_then(|prefix| prefix.capture.as_mut())
    {
        capture.blind.get_or_insert(blind);
    }
    rows
}

/// Close the context journal with its final rows: the video failures the
/// input loop did not write, the attempt failure and the
/// input failures.
fn close_context(
    worker: &WorkerSession, owner: JournalOwner, rows: FinalRows,
    streams: &mut BTreeMap<StreamId, StreamSummary>, failure: Option<CaptureError>,
) {
    let health = rows.context(failure
        .and_then(|error| worker.session_time().map(|at| (error.failure(), at))));
    match owner.finish_with(health) {
        Ok(summary) => { streams.insert(StreamId::Context, summary); }
        Err(error) => report_attempt(worker, &ProbeError::from(error).to_error(FailureComponent::Journal)),
    }
}

/// Close every journal except the context journal, whose final rows wait for
/// the faults that closing the others reports; return its owner. The input
/// journal closes with the input blind rows (INP-13).
fn close_journals(
    worker: &WorkerSession, owners: Vec<(StreamId, JournalOwner)>, rows: &mut FinalRows,
    streams: &mut BTreeMap<StreamId, StreamSummary>,
) -> Option<JournalOwner> {
    let mut context_owner = None;
    for (stream, owner) in owners {
        if stream == StreamId::Context {
            context_owner = Some(owner);
            continue;
        }
        let finished = if stream == StreamId::Input { owner.finish_with(rows.take_input()) } else { owner.finish() };
        match finished {
            Ok(summary) => { streams.insert(stream, summary); }
            Err(error) => report_attempt(worker, &ProbeError::from(error).to_error(FailureComponent::Journal)),
        }
    }
    context_owner
}

/// Check the written journals against the admitted producer prefixes, then
/// complete the admitted prefix at its cutoff.
fn verify_prefixes(
    worker: &WorkerSession, prefix: &input::InputPrefix, streams: &BTreeMap<StreamId, StreamSummary>, video: &[MonitorVideo],
) {
    let matches_prefix = |id, prefix: &input::ReceiptPrefix| streams.get(&id).is_some_and(|summary| {
        summary.matches_queued(prefix.queued, prefix.last_queued)
    });
    let frame_count = video.iter().map(|monitor| monitor.slots).sum::<u64>();
    let frames_match = streams.get(&StreamId::Frames).is_some_and(|summary| summary.data_rows == frame_count);
    if !matches_prefix(StreamId::Input, &prefix.input)
        || !matches_prefix(StreamId::Context, &prefix.context)
        || !frames_match
    {
        report_attempt(worker, &unavailable("The written journals do not match the admitted producer prefixes").to_error(FailureComponent::Journal));
    } else if let Some(cutoff) = prefix.cutoff {
        worker.complete_prefix(cutoff);
    }
}

/// The Recorder's completion text for a published attempt.
fn completion_message(
    worker: &WorkerSession, outcome: CaptureDisposition, layout: &AttemptLayout, frame_count: u64, unavailable_video: usize,
    diagnostics: &DiagnosticContext, video_reports: &[crate::session::VideoReport], input_lost: bool, input_report: Option<&ReportOutcome>,
) -> Result<String, CaptureError> {
    let root = layout.root().display();
    let mut message = match outcome {
        CaptureDisposition::VideoUnavailable => {
            let mut message = format!("Recording incomplete. Video unavailable on {unavailable_video} selected monitor(s). Saved {frame_count} verified frames.\n{root}");
            for report in video_reports {
                message.push_str(&format!("\nMonitor {} · {}", report.monitor.0, report.outcome));
            }
            message
        }
        CaptureDisposition::InputUnavailable => format!(
            "Recording incomplete. The input prefix could not be certified. Saved {frame_count} verified video frames.\n{root}"),
        CaptureDisposition::ApprovalSuppressed => format!(
            "Recording incomplete. No video frames met the foreground approval policy.\n{root}"),
        CaptureDisposition::StoppedBeforeFirstFrame if !worker.started() => format!(
            "Recording cancelled before capture started.\n{root}"),
        CaptureDisposition::StoppedBeforeFirstFrame => format!(
            "Recording incomplete. No video frames were verified before Stop.\n{root}"),
        CaptureDisposition::Recorded => {
            // Unsaved stills are recorded losses of a complete recording (C6).
            let unsaved = diagnostics.streams.get(&StreamId::Stills).map_or(0, |stills| {
                stills.unavailable_by_reason.values().fold(stills.dropped, |total, count| total.saturating_add(*count))
            });
            if unsaved == 0 {
                format!("Recording complete. Frames: {frame_count}.\n{root}")
            } else {
                format!("Recording complete with recorded losses ({unsaved} stills not saved). Frames: {frame_count}.\n{root}")
            }
        }
        CaptureDisposition::Pending | CaptureDisposition::Failed =>
            return Err(unavailable("The recording manifest has an unexpected final disposition").to_error(FailureComponent::PackageMetadata)),
    };
    if let Some(summary) = diagnostics.source_evidence.as_ref().map(|evidence| evidence.summary()) {
        if let Some(mode) = summary.mode_label() {
            message.push_str(&format!("\nCapture source: {mode}."));
        }
    }
    if input_lost {
        message.push_str("\nInput capture was degraded.");
        if let Some(report) = input_report {
            message.push_str(&format!(" {report}"));
        }
    }
    Ok(message)
}

fn spawn_journal(
    journals: &mut JournalGroup, worker: &WorkerSession, stream: StreamId, path: std::path::PathBuf, limits: JournalLimits,
    health: Option<crate::package::journal::CaptureHealthReceiver>,
) -> (JournalIngress, JournalOwner) {
    let reporter = worker.clone();
    let on_failure = move |error: &JournalError| {
        reporter.report_fault(FaultReport::attempt(&CaptureError::journal(journal_operation(error.step), error)));
    };
    if let Some(health) = health {
        debug_assert_eq!(stream, StreamId::Context);
        journals.add_context(path, limits, health, on_failure)
    } else {
        journals.add(stream, path, limits, on_failure)
    }
}

fn package_error(error: PackageError) -> CaptureError {
    if let PackageError::Io { operation, source } = error {
        let code = source.raw_os_error();
        let detail = crate::package::diagnostics::cause::IoFailure::from_io(source);
        let message = match code {
            Some(code) => format!("{}: {detail} (system code {code}).", operation.message()),
            None => format!("{}: {detail}.", operation.message()),
        };
        return CaptureError::owned(FailureComponent::PackageMetadata, operation.message(), code, message).with_io(detail);
    }
    let (operation, code) = match &error {
        PackageError::InconsistentInventory => ("Reconcile the closed recording inventory", None),
        _ => ("Read the recording package", None),
    };
    CaptureError::owned(FailureComponent::PackageMetadata, operation, code, error.to_string())
}

fn journal_operation(step: JournalStep) -> &'static str {
    match step {
        JournalStep::Start => "Start the journal owner",
        JournalStep::Create => "Create the journal file",
        JournalStep::Order => "Order the journal stream",
        JournalStep::Reserve => "Reserve lifecycle room in the journal queue",
        JournalStep::Encode => "Encode the journal row",
        JournalStep::Append => "Append the journal row",
        JournalStep::BufferedFlush => "Flush the journal buffer",
        JournalStep::OsFlush => "Flush the journal to disk",
        JournalStep::Read => "Read the flushed journal prefix",
        JournalStep::Rewrite => "Rewrite the current journal",
        JournalStep::Replace => "Replace the corrected journal",
        JournalStep::Reopen => "Reopen the corrected journal",
        JournalStep::Close => "Close the journal",
    }
}

/// What the capture owners recorded; empty when the attempt failed before they started.
#[derive(Default)]
struct RecordedVideo {
    video: Vec<MonitorVideo>,
    png: Option<PngCounters>,
    png_withdrawals: live_repair::Withdrawals,
    images: Option<Vec<ImageFile>>,
    cursors: Option<Vec<ImageFile>>,
    input: Option<input::InputPrefix>,
    failure: Option<ProbeError>,
    required_finalization_failure: Option<&'static str>,
    /// Frames rows of monitors whose worker was blocked in a native call (§6.2 row 21).
    undelivered_frames: Vec<UndeliveredFrames>,
    frames_summary: Option<StreamSummary>,
    /// Each ready monitor's capture mode: its startup mode until its owner
    /// joins, then its last mode.
    monitor_capture: Vec<MonitorCapture>,
    /// Every capture mode of each joined monitor.
    monitor_epochs: Vec<MonitorCapture>,
}

#[derive(Clone, Copy)]
pub(super) enum RecordingReport {
    Video(VideoFailure),
    Input(InputFailure),
}

impl RecordingReport {
    fn submit(self, worker: &WorkerSession, reports: Option<&pipeline::channel::Sender<Self>>) {
        use pipeline::channel::Delivery;
        if let Some(sender) = reports {
            if !matches!(sender.send_counted(self, |oldest| oldest.unavailable(worker)), Delivery::Closed) {
                return;
            }
        }
        self.unavailable(worker);
    }

    fn unavailable(&self, worker: &WorkerSession) {
        let outcome = ReportOutcome::Unavailable { native_code: None };
        match self {
            Self::Video(failure) => worker.set_video_report(failure.monitor, outcome),
            Self::Input(failure) => worker.set_input_report_for(*failure, outcome),
        }
    }
}

fn record(
    worker: &WorkerSession, layout: &AttemptLayout, input: JournalIngress,
    context: JournalIngress, frames: video::Frames, stills: JournalIngress,
    #[cfg(test)] frame_policy: &context::FramePolicy, media: Vec<(context::MediaPolicy, context::MediaPolicy)>,
    png_setup: (still_png::Inbox, Vec<still_rows::Rows>, still_png::Worker), foreground: context::ForegroundInbox, buffer: readback::BufferInputs, buffer_input: pipeline::channel::Sender<input::Session>, controls: controller::ControlInbox,
    topology: display::topology::Topology, buffer_topology: display::topology::BufferTopology,
    mut disk: disk::Sampler, png_alive: mpsc::Sender<()>, correction_done: mpsc::Receiver<()>,
    monitors: controller::MonitorLaunch,
) -> Result<RecordedVideo, ProbeError> {
    let cancelled = || Ok(RecordedVideo {
        images: Some(Vec::new()), cursors: Some(Vec::new()), input: Some(input::InputPrefix::cancelled()), ..RecordedVideo::default()
    });
    if worker.stop_requested() {
        return cancelled();
    }
    worker.startup_step(StartupStep::MediaFoundation);
    let _apartment = com_apartment().map_err(|error| error.owned_by(FailureComponent::Video))?;
    let media_foundation = std::sync::Arc::new(mf::Runtime::initialize().map_err(|error| error.owned_by(FailureComponent::Video))?);
    worker.startup_step(StartupStep::DisplaysAndEncoders);
    let borderless = wgc::request_borderless();
    if worker.stop_requested() {
        return cancelled();
    }
    // Optional file resources are read before the native input/capture owners
    // start. The controller remains responsive if Windows blocks this IO.
    let executable_versions = context::ExecutableVersions::read(worker.config());
    if worker.stop_requested() {
        return cancelled();
    }
    let recorded = (|| {
        let (png, mut lanes, mut still_worker) = png_setup;
        still_worker.connect_boundaries(&worker.pipeline_notify())?;
        png.connect_writes(buffer.png_writes.clone());
        let still_rows = lanes.pop().expect("the input still producer has a lane");
        let mut lanes = lanes.into_iter();
        let cursor_port = still_worker.connect_cursor(std::sync::Arc::new(pipeline::Wake::for_messages(worker.buffer_endpoint()?.wake.clone())));
        let (png_result, still_result) = mpsc::sync_channel(1);
        let png_layout = layout.clone();
        let png_session = worker.clone();
        let png_work = Box::new(move || {
                png_session.bind_correction_input(controller::CorrectionOwner::Png);
                let _alive = png_alive;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    still_worker.run_with_disk(&png_layout, stills, &png_session, Some(&mut disk))
                }));
                let Ok(result) = result else { return };
                if png_result.send(result).is_err() { return; }
                loop {
                    let due = disk.service(&png_session);
                    if !matches!(correction_done.recv_timeout(due.saturating_duration_since(std::time::Instant::now())),
                        Err(mpsc::RecvTimeoutError::Timeout)) { break; }
                }
        });
        let (reports, reporter_work, reports_done) = prepare_reporter(worker.clone(), layout.clone());
        let reports = Some(reports);
        let mut recorded = RecordedVideo::default();
        let started = start_monitors(
            worker, layout, &frames, #[cfg(test)] frame_policy, media, topology, borderless, &reports, &png, &mut lanes,
            &mut recorded.monitor_capture, buffer, monitors, png_work, reporter_work, &media_foundation,
        );
        let (completed, still_endpoints) = started?;
        let input = if worker.stop_requested() {
            Some(input::InputPrefix::cancelled())
        } else {
            worker.startup_step(StartupStep::InputHelper);
            match input::with_journal(&buffer_input, controls, layout, foreground, input, context,
                worker, buffer_topology, cursor_port, still_endpoints, still_rows.clone(), reports.clone(),
                executable_versions) {
                Ok(prefix) => Some(prefix),
                Err(error) => {
                    report_attempt(worker, &error.to_error(FailureComponent::Receiver));
                    None
                }
            }
        };
        drop(reports);
        let worker_error = match completed.recv() {
            Ok(results) => collect_monitors(results, input.as_ref().map(|prefix| prefix.cutoff), &mut recorded),
            Err(_) => Some(unavailable("The controller closed before delivering monitor results")),
        };
        let _ = reports_done.recv();
        worker.finish_activity_reports();
        drop(still_rows);
        drop(lanes);
        drop(png);
        let still_error = receive_png_result(still_result, &mut recorded);
        recorded.input = input;
        recorded.failure = worker_error.or(still_error);
        Ok(recorded)
    })();
    // Every video worker has exited: the merge owner releases the remaining
    // lane rows and closes the frames ingress.
    let undelivered = frames.finish();
    recorded.map(|mut recorded| {
        match undelivered {
            Ok(output) => {
                recorded.undelivered_frames = output.undelivered;
                match output.stream {
                    Ok(summary) => recorded.frames_summary = Some(summary),
                    Err(error) => { recorded.failure.get_or_insert(error.owned_by(FailureComponent::Journal)); }
                }
                let mut published = output.video;
                for monitor in &mut recorded.video {
                    if let Some(written) = published.iter_mut().find(|written| written.monitor == monitor.monitor) {
                        monitor.segments = std::mem::take(&mut written.segments);
                        monitor.slots = written.slots;
                        monitor.encoded = written.encoded;
                        monitor.repaired_samples = written.repaired_samples;
                        monitor.approval_suppressed = written.approval_suppressed;
                        monitor.counters.indexed_encoded = written.counters.indexed_encoded;
                        monitor.counters.missing_by_reason = written.counters.missing_by_reason.clone();
                        monitor.counters.repeated = written.counters.repeated;
                        monitor.counters.changed_frame_arrived_late = written.counters.changed_frame_arrived_late;
                        monitor.intervals_without_video = written.intervals_without_video;
                        monitor.short_intervals_without_video = written.short_intervals_without_video;
                        monitor.open_interval = None;
                    }
                }
            },
            Err(error) => { recorded.failure.get_or_insert(error.owned_by(FailureComponent::Journal)); }
        }
        recorded
    })
}

/// The PNG worker's result: its counters, its published images and its error.
type PngResult = (PngCounters, Vec<ImageFile>, Result<live_repair::Withdrawals, ProbeError>);

/// Receive the closed still journal and image inventory into `recorded`, and
/// return its error. The worker returns an error or exits only on a still
/// journal failure (§6.2 row 1, F). An encoder exit is reported by the worker
/// itself as an auxiliary activity loss (row 16) and does not end the worker.
fn receive_png_result(result: mpsc::Receiver<(PngResult, Vec<ImageFile>)>, recorded: &mut RecordedVideo) -> Option<ProbeError> {
    match result.recv() {
        Ok(((counters, images, result), cursors)) => {
            recorded.cursors = Some(cursors);
            recorded.png = Some(counters);
            recorded.images = Some(images);
            match result {
                Ok(withdrawals) => { recorded.png_withdrawals = withdrawals; None }
                Err(error) => Some(error.owned_by(FailureComponent::Stills)),
            }
        }
        Err(_) => Some(unavailable("The still journal worker terminated unexpectedly").owned_by(FailureComponent::Stills)),
    }
}

/// Prepare the diagnostic report writer. Each selected monitor can report a
/// terminal video failure once. Report writes are independent of admission
/// and capture/video threads. A closed report input yields the existing unavailable outcome.
fn prepare_reporter(worker: WorkerSession, layout: AttemptLayout)
    -> (pipeline::channel::Sender<RecordingReport>, Box<dyn FnOnce() + Send>, mpsc::Receiver<()>) {
    let (reports, mut pending_reports) = pipeline::channel::channel::<RecordingReport>(Default::default());
    let (alive, done) = mpsc::channel::<()>();
    let run = Box::new(move || {
        let _alive = alive;
        pending_reports.bind();
        // Producers submit once per failed monitor and once per admitted input
        // failure. These existing limits bound the total over the whole attempt.
        let limit = worker.config().monitors().len() + MAX_INPUT_FAILURES;
        let mut pending = std::collections::VecDeque::new();
        loop {
            for _ in 0..pipeline::channel::CAPACITY.min(limit - pending.len()) {
                let Ok(failure) = pending_reports.try_recv() else { break; };
                pending.push_back(failure);
            }
            let Some(failure) = pending.pop_front() else {
                if pending_reports.is_closed() && pending_reports.is_empty() { break; }
                pending_reports.wait(None);
                continue;
            };
            let mut context = DiagnosticContext::for_config(worker.config());
            context.attempt = Some(layout.id().clone());
            match failure {
                RecordingReport::Video(failure) => {
                    context.session_time_us = failure.at;
                    context.failed_monitor = Some(failure.monitor);
                    let outcome = DiagnosticSnapshot::new(failure.failure).with_context(context).write();
                    worker.set_video_report(failure.monitor, outcome);
                }
                RecordingReport::Input(failure) => {
                    context.session_time_us = Some(failure.at);
                    let outcome = DiagnosticSnapshot::new(failure.failure).with_context(context).write();
                    worker.set_input_report_for(failure, outcome);
                }
            }
        }
    });
    (reports, run, done)
}

/// Prepare the native inputs for the controller's capture and video launch.
fn start_monitors(
    worker: &WorkerSession, layout: &AttemptLayout, frames: &video::Frames, #[cfg(test)] frame_policy: &context::FramePolicy,
    media: Vec<(context::MediaPolicy, context::MediaPolicy)>,
    topology: display::topology::Topology, borderless: bool, reports: &Option<pipeline::channel::Sender<RecordingReport>>,
    png: &still_png::Inbox, lanes: &mut impl Iterator<Item = still_rows::Rows>, monitor_capture: &mut Vec<MonitorCapture>,
    buffer: readback::BufferInputs, monitors: controller::MonitorLaunch,
    png_work: Box<dyn FnOnce() + Send>, reporter: Box<dyn FnOnce() + Send>, media_foundation: &std::sync::Arc<mf::Runtime>,
) -> Result<(mpsc::Receiver<Vec<controller::media::VideoResult>>, BTreeMap<MonitorId, stills::Requests>), ProbeError> {
    let (capture_setups, setups) = mpsc::sync_channel(worker.config().monitors().len());
    let capture_session = worker.clone();
    #[cfg(test)]
    let fixture = frame_policy.clone();
    let capture = Box::new(move || monitor::run_group(&capture_session, #[cfg(test)] &fixture, &topology, borderless, setups, buffer));
    let (result, completed) = mpsc::sync_channel(1);
    let mut launch = controller::media::MediaStart { png: png_work, reporter, capture, videos: Vec::new(), result };
    for ((selected, ready), (capture_policy, policy)) in worker.config().monitors().iter().cloned().zip(monitors.ready).zip(media) {
        let frames = frames.producer(selected.id)?;
        let session = worker.clone();
        let layout = layout.clone();
        let report = reports.clone();
        let png = png.clone();
        let rows = lanes.next().expect("each monitor has a still producer lane");
        let setup = capture_setups.clone();
        let runtime = media_foundation.clone();
        launch.videos.push((selected.id, Box::new(move || {
            let _runtime = runtime;
            video::run(&selected, &session, &layout, &frames, policy, capture_policy, setup, ready, report, png, rows)
        })));
    }
    drop(capture_setups);
    monitors.start.send(controller::media::LaunchRequest::Media(launch)).map_err(|_| unavailable("The controller closed monitor startup"))?;
    worker.wake();
    let ready = monitors.admitted.recv().unwrap_or_default();
    if ready.len() != worker.config().monitors().len() && !worker.stop_requested() {
        // The owner reports its native failure. A disconnected readiness sender
        // can be observed first, so close admission without inventing a primary cause.
        worker.request_stop();
    }
    let mut stills = BTreeMap::new();
    for monitor::Ready { capture, stills: endpoint } in ready {
        stills.insert(capture.geometry.id.monitor, endpoint);
        monitor_capture.push(capture);
    }
    Ok((completed, stills))
}

/// Apply the controller-collected monitor results to `recorded`: its video, its capture
/// modes and the first required finalization failure. Each owner's last
/// capture mode replaces its startup mode. A monitor must close at the
/// input's admission boundary, when the input closed. Returns the first owner error.
fn collect_monitors(
    owners: Vec<controller::media::VideoResult>, input_cutoff: Option<Option<AdmissionBoundary>>, recorded: &mut RecordedVideo,
) -> Option<ProbeError> {
    let mut worker_error = None;
    for (id, outcome) in owners {
        match outcome {
            Ok(result) => {
                if let Some(mut mode) = result.epochs.last().cloned() {
                    mode.counters = result.capture;
                    if let Some(previous) = recorded.monitor_capture.iter_mut().find(|monitor| monitor.geometry.id.monitor == id) {
                        *previous = mode;
                    } else {
                        recorded.monitor_capture.push(mode);
                    }
                }
                recorded.monitor_epochs.extend(result.epochs);
                match result.outcome {
                    Ok(capture_cutoff) => {
                        if let Some(cutoff) = input_cutoff && capture_cutoff != cutoff {
                            worker_error.get_or_insert_with(|| unavailable("A monitor closed at the wrong admission boundary")
                                .owned_by(FailureComponent::Controller));
                        }
                    }
                    Err(error) => { worker_error.get_or_insert(error.owned_by(FailureComponent::Video)); }
                }
                recorded.required_finalization_failure =
                    recorded.required_finalization_failure.or(result.required_finalization_failure);
                recorded.video.push(result.video);
            }
            Err(error) => { worker_error.get_or_insert(error.owned_by(FailureComponent::Video)); }
        }
    }
    worker_error
}

fn capture_device(adapter: &IDXGIAdapter1) -> Result<ID3D11Device, ProbeError> {
    let mut device: Option<ID3D11Device> = None;
    // An explicit adapter requires DRIVER_TYPE_UNKNOWN.
    stage(unsafe {
        D3D11CreateDevice(
            adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None, D3D11_SDK_VERSION, Some(&mut device), None, None,
        )
    }, "Create the D3D11 video device")?;
    let device = device.ok_or_else(|| unavailable("D3D11 did not return a device"))?;
    let context = stage(unsafe { device.GetImmediateContext() }, "Get the D3D11 context")?;
    let multithread: ID3D11Multithread = stage(context.cast(), "Protect the shared D3D11 context")?;
    // Hardware MFTs may share this device through the DXGI device manager.
    // Retain protection even when application GPU work has a single owner.
    // The return value reports the previous protection state.
    let _ = unsafe { multithread.SetMultithreadProtected(true) };
    Ok(device)
}

pub(super) fn displays() -> Result<Vec<crate::platform::Display>, ProbeError> {
    Ok(display::enumerate()?.into_iter().map(|display| {
        let label = format!("{} · {}×{}", display.name, display.bounds.width(), display.bounds.height());
        crate::platform::Display { key: display.key, label }
    }).collect())
}

pub(crate) fn replace_manifest(
    pending: &std::path::Path, manifest: &std::path::Path,
    before_replace: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    before_replace()?;
    move_file(pending, manifest, true)
}
