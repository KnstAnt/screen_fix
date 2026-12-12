#[cfg(test)]
use std::thread;
use std::{
    sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{Receiver, SyncSender, TryRecvError, sync_channel}},
    time::{Duration, Instant},
};

use windows::{
    Graphics::{Capture::{GraphicsCaptureItem, GraphicsCaptureSession}, SizeInt32},
    Win32::{
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT},
        },
        System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop,
    },
    core,
};

use crate::{
    devlog::{RunLog, devlog},
    capture::frame::{CaptureColor, FrameExtent, FrameMetadata, MonitorGeometry},
    package::{diagnostics::{Failure, FailureComponent}, metadata::{CaptureCounters, MonitorCapture}, outcome::HealthKind},
    protocol::{AdmissionEpoch, CaptureEpoch, FrameId, FrameSequence, GeometryEpoch, GeometryId, MonitorId, QpcTick, SessionTimeUs},
    config::SelectedMonitor,
    platform::windows::controller::{PauseProducer, Receipt, RecordingStart, SuspendMarks, SuspendWatch, WorkerSession},
    session::{AdmissionBoundary, fault::FaultReport},
};

use super::{
    context::FrameApproval, ProbeError, capture_device, clock, com_apartment,
    display::{self, topology::{Output, Snapshot}}, encoder, gpu, hdr, native, pixels, readback, slots, stage, still_png,
    still_rows, stills, unavailable, video, wgc,
};

// The span owns only feature-gated diagnostic state; the expression and all
// its early returns retain the original behavior with either build option.
macro_rules! timed_video {
    ($stats:expr, $stage:ident, $body:expr) => {{
        #[cfg(feature = "dev-log")]
        let _span = $stats.span(super::video_diagnostics::Stage::$stage);
        $body
    }};
}

/// The bound on one GPU video conversion.
pub(super) const CONVERSION_DEADLINE: Duration = Duration::from_secs(3);
const CONVERSION_TIMED_OUT: &str = "GPU video conversion did not complete within 3 seconds";
/// The bound on draining the stills of a pause or Stop boundary.
const STILL_DRAIN_WAIT: Duration = Duration::from_secs(3);
/// The interval between device-removal checks of the capture GPU.
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const NANOS_PER_SECOND: u64 = 1_000_000_000;
/// The largest lead of a WGC present timestamp over its dequeue that is
/// accepted as a present time: two refresh intervals at 48 Hz.
const MAX_PRESENT_LEAD_US: i64 = 42_000;
/// The capture pacing interval: one frame period at the configured pace.
pub(super) fn capture_interval(worker: &WorkerSession) -> Duration {
    Duration::from_nanos(NANOS_PER_SECOND / u64::from(worker.config().profile().capture_pace().frames_per_second()))
}

/// A frame in video conversion, with its conversion deadline.
struct PendingConversion {
    sample: gpu::PendingSample,
    metadata: FrameMetadata,
    deadline: Instant,
}

type Texture = Arc<ID3D11Texture2D>;

pub(super) struct Ready {
    pub capture: MonitorCapture,
    pub stills: stills::Requests,
}

pub(super) struct FormatRequest {
    pub at: SessionTimeUs,
    pub output: Option<Output>,
    /// The capture device for the new output, created by this capture owner;
    /// none when the monitor is missing.
    pub device: Option<ID3D11Device>,
    pub reply: SyncSender<FormatReply>,
}

pub(super) enum FormatReply {
    Missing,
    Ready { device: ID3D11Device, encoding: Option<gpu::Encoding>, output: Output },
    ChangedAgain,
}

pub(super) struct Completion {
    /// The admission boundary capture closed at: none when the recording
    /// never started or closed without one.
    pub outcome: Result<Option<AdmissionBoundary>, ProbeError>,
    pub counters: CaptureCounters,
    pub epochs: Vec<MonitorCapture>,
}

pub(super) struct VideoTarget {
    pub geometry_updates: super::pipeline::channel::Sender<Option<crate::capture::frame::MonitorGeometry>>,
    pub send: super::pipeline::channel::Sender<video::Observation>,
    pub device: ID3D11Device,
    pub adapter: display::AdapterId,
    pub source_bounds: crate::protocol::PhysicalRect,
    pub encoding: gpu::Encoding,
    /// Hardware encoder candidates rejected before `encoding` qualified.
    pub rejected: usize,
    pub unavailable: Arc<AtomicBool>,
    pub evidence: super::pipeline::channel::Sender<slots::TimedMark>,
    pub reconfigure: super::pipeline::channel::Sender<FormatRequest>,
    /// Encoder self-check pictures requested while a format request is pending.
    pub probes: super::pipeline::channel::Receiver<encoder::Probe>,
}

#[cfg(test)]
use super::context::FramePolicy;

pub(super) struct Setup {
    pub media: super::context::MediaPolicy,
    pub selected: SelectedMonitor,
    pub video: VideoTarget,
    pub png: still_png::Inbox,
    pub rows: still_rows::Rows,
    pub ready: SyncSender<Ready>,
    pub finished: SyncSender<Completion>,
}

pub(super) fn run_group(worker: &WorkerSession, #[cfg(test)] policy: &FramePolicy, topology: &display::topology::Topology,
    borderless: bool, setups: Receiver<Setup>, buffer: readback::BufferInputs) {
    let mut stop = StopOnError(Some(worker));
    let Some(capture_wake) = worker.pipeline_notify().bind_capture() else {
        let error = unavailable("Capture notifications were not initialized");
        worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
        return;
    };
    let _apartment = match com_apartment() {
        Ok(apartment) => apartment,
        Err(error) => {
            worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
            return;
        }
    };
    #[cfg(feature = "dev-log")]
    let _diagnostics = super::gpu_diagnostics::Owner;
    let mut inputs = Vec::new();
    let mut signals = Vec::new();
    for Setup { media, selected, video, png, rows, ready, finished } in setups {
        inputs.push((selected, video, png, CaptureCounters::default(), Vec::new()));
        signals.push((media, rows, ready, finished));
    }
    if inputs.is_empty() { return; }
    let readback::BufferInputs { downloads, selection, drained, progress, selected: watches, png_writes: _ } = buffer;
    let progress = std::rc::Rc::new(std::cell::RefCell::new((Instant::now(), Some(progress))));
    let mut retirements = Vec::new();
    let mut owners = Vec::new();
    let mut results = Vec::new();
    for (((selected, video, png, counters, epochs), (media, rows, ready, finished)), (watch, drain_reports)) in inputs.iter_mut().zip(signals).zip(watches) {
        let opened = open_monitor(selected, worker, #[cfg(test)] policy, media, topology, borderless, ready, video, png, rows, counters, epochs)
            .and_then(|mut owner| {
                owner.observations.watch = Some(watch);
                owner.observations.drain_reports = Some(drain_reports);
                owner.observations.progress = progress.clone();
                owner.observations.selection = Some((selection.clone(), worker.pipeline_notify()));
                owner.readbacks.selection = Some(selection.clone());
                owner.readbacks.downloads = Some((downloads.clone(), worker.pipeline_notify()));
                if let Some(converter) = &mut owner.video.converter {
                    converter.downloads = owner.readbacks.downloads.clone();
                }
                Ok(owner)
            });
        match opened {
            Ok(owner) => {
                retirements.push(CompletionGuard { owner: owner.completion.clone(), worker });
                owners.push(Some(owner));
                results.push((finished, None));
            }
            Err(error) => {
                worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
                worker.request_stop();
                owners.push(None);
                results.push((finished, Some(Err(error))));
            }
        }
    }
    let start = if let Some(owner) = owners.iter_mut().flatten().next() {
        match owner.input_prefix.wait_for_start(|| worker.attempt_origin()) {
            Ok(start) => start,
            Err(error) => {
                worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
                worker.request_stop();
                if let Some(index) = owners.iter().position(Option::is_some) { results[index].1 = Some(Err(error)); }
                None
            }
        }
    } else { None };
    let mut states: Vec<_> = owners.iter_mut().zip(&mut results).map(|(owner, (_, result))| {
        let owner = owner.as_mut()?;
        let Some(start) = start else {
            result.get_or_insert(Ok(None));
            return None;
        };
        owner.observations.arm_start(start.boundary, owner.mode.geometry.id);
        Some(MonitorPass::Capturing(CaptureState { start, intake: Intake::new(worker), retained: Vec::new(), pause: None }))
    }).collect();
    loop {
        capture_wake.take();
        let mut active = false;
        let mut immediate = false;
        let mut earliest = None;
        for ((owner, state), (_, result)) in owners.iter_mut().zip(&mut states).zip(&mut results) {
            let (Some(owner), Some(current)) = (owner.as_mut(), state.as_mut()) else { continue };
            let poll = match current {
                MonitorPass::Capturing(capture) => owner.poll_capture(capture),
                MonitorPass::Stopping(drain) => owner.poll_stop(drain),
            };
            match poll {
                Ok(CapturePoll::Ready) => { immediate = true; active = true; }
                Ok(CapturePoll::Wait(deadline)) => {
                    active = true;
                    if let Some(at) = deadline { earliest = Some(earliest.map_or(at, |old: Instant| old.min(at))); }
                }
                Ok(CapturePoll::Closed(Some(prefix))) if matches!(current, MonitorPass::Capturing(_)) => {
                    // Release any outstanding admission lease before draining this monitor.
                    *state = None;
                    *state = Some(MonitorPass::Stopping(owner.begin_stop(prefix)));
                    immediate = true;
                    active = true;
                }
                Ok(CapturePoll::Closed(cutoff)) => { owner.observations.watch.take(); *state = None; *result = Some(Ok(cutoff)); }
                Err(error) => {
                    owner.observations.watch.take();
                    worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
                    worker.request_stop();
                    *state = None;
                    *result = Some(Err(error));
                }
            }
        }
        if !active { break; }
        if !immediate {
            #[cfg(feature = "dev-log")]
            let _park = owners.iter().flatten().next().map(|owner|
                owner.video.diagnostics.span(super::video_diagnostics::Stage::CapturePark));
            capture_wake.wait(earliest);
        }
    }
    drop(states);
    for (owner, (_, result)) in owners.into_iter().zip(&mut results) {
        if let Some(owner) = owner {
            let closing = owner.close_capture(result.take().expect("capture has a terminal outcome"));
            if closing.is_err() { worker.request_stop(); }
            *result = Some(closing);
        }
    }
    drop(retirements);
    drop(downloads);
    drop(selection);
    if drained.recv().is_err() {
        let error = unavailable("The shared CPU download thread terminated unexpectedly");
        worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
        worker.request_stop();
    }
    for ((_, _, _, counters, epochs), (finished, result)) in inputs.into_iter().zip(results) {
        let outcome = result.expect("capture finished").map_err(|error| error.owned_by(FailureComponent::Capture));
        let _ = finished.send(Completion { outcome, counters, epochs });
    }
    stop.0 = None;
}

/// The admission check that rejected a dequeued frame (`dev-log` only).
#[derive(Clone, Copy, Debug)]
enum Reject {
    AdmissionClosed,
    BeforeBoundary,
    NegativeSource,
    BeforeGeometry,
    NonMonotonic,
    SourceAfterReceipt,
}

/// Development log of frame admission: the first rejections in full, then
/// one line of per-condition counts per second. Inert without `dev-log`.
#[derive(Default)]
struct AdmissionLog {
    detailed: u32,
    counts: [u64; 6],
    /// Frames refused by approval: the first of each run in full, then the
    /// per-second count.
    approval_run: bool,
    approval: u64,
    window_start: Option<Instant>,
    /// The capture epoch whose first accepted frame was logged.
    accepted: Option<AdmissionEpoch>,
}

impl AdmissionLog {
    const DETAILED: u32 = 20;
    const WINDOW: Duration = Duration::from_secs(1);

    fn reject(&mut self, reason: Reject, detail: impl FnOnce() -> String) {
        if !crate::devlog::ENABLED {
            return;
        }
        self.counts[reason as usize] += 1;
        if self.detailed < Self::DETAILED {
            self.detailed += 1;
            devlog!("monitor", "frame rejected #{} {reason:?}: {}", self.detailed, detail());
        }
        self.tick();
    }

    /// Emit the summary once per `WINDOW`.
    fn tick(&mut self) {
        let now = Instant::now();
        let start = *self.window_start.get_or_insert(now);
        if now.duration_since(start) >= Self::WINDOW {
            self.summarize();
            self.window_start = Some(now);
        }
    }

    fn reject_approval(&mut self, detail: impl FnOnce() -> String) {
        if !crate::devlog::ENABLED {
            return;
        }
        if std::mem::replace(&mut self.approval_run, true) {
            self.approval += 1;
        } else {
            devlog!("monitor", "frames rejected by approval from: {}", detail());
        }
        self.tick();
    }

    /// An approved frame ends a run of approval rejections.
    fn approved(&mut self) {
        self.approval_run = false;
    }

    /// The first accepted frame of each capture epoch, after the summary of
    /// the rejections before it.
    fn accept(&mut self, epoch: AdmissionEpoch, detail: impl FnOnce() -> String) {
        if crate::devlog::ENABLED && self.accepted.replace(epoch) != Some(epoch) {
            self.summarize();
            devlog!("monitor", "first frame accepted by time admission epoch={}: {}", epoch.0, detail());
        }
    }

    fn summarize(&mut self) {
        let approval = std::mem::take(&mut self.approval);
        if approval != 0 {
            devlog!("monitor", "further frames rejected by approval since last summary: {approval}");
        }
        if self.counts.iter().any(|&count| count != 0) {
            let [closed, boundary, negative, geometry, monotonic, after] = std::mem::take(&mut self.counts);
            devlog!("monitor", "frames rejected since last summary: AdmissionClosed={closed} BeforeBoundary={boundary} \
                NegativeSource={negative} BeforeGeometry={geometry} NonMonotonic={monotonic} SourceAfterReceipt={after}");
        }
    }
}

impl Drop for AdmissionLog {
    fn drop(&mut self) {
        if crate::devlog::ENABLED {
            self.summarize();
        }
    }
}

/// The three video pressure conditions of a capture owner (`dev-log` only).
struct PressureLog {
    queue_full: RunLog,
    no_input: RunLog,
    busy: RunLog,
}

impl Default for PressureLog {
    fn default() -> Self {
        Self {
            queue_full: RunLog::new("monitor", "video pressure: video queue full"),
            no_input: RunLog::new("monitor", "video pressure: no encoder input for converted frame"),
            busy: RunLog::new("monitor", "video pressure: conversion busy"),
        }
    }
}

struct StopOnError<'a>(Option<&'a WorkerSession>);

impl Drop for StopOnError<'_> {
    fn drop(&mut self) {
        if let Some(worker) = self.0 {
            worker.request_stop();
        }
    }
}

pub(super) fn report_video_ready(worker: &WorkerSession, monitor: MonitorId, encoding: gpu::Encoding, rejected: usize) {
    let format = encoding.format;
    devlog!("video", "encoder ready m{} source={:?} encoded={:?} fps={} software={} rejected_candidates={rejected}",
        monitor.0, format.source, format.encoded, format.fps, encoding.software);
    worker.video_ready(crate::session::ReadyVideo {
        monitor, physical_size: format.source, encoded_size: format.encoded, fps: format.fps, software: encoding.software,
    });
}

fn open_monitor<'a>(
    selected: &'a SelectedMonitor, worker: &'a WorkerSession, #[cfg(test)] frame_policy: &'a FramePolicy, media: super::context::MediaPolicy,
    topology: &'a display::topology::Topology, borderless: bool, ready: SyncSender<Ready>,
    video: &'a mut VideoTarget, png: &'a still_png::Inbox, rows: still_rows::Rows,
    counters: &'a mut CaptureCounters, epochs: &'a mut Vec<MonitorCapture>,
) -> Result<CaptureOwner<'a>, ProbeError> {
    if !stage(GraphicsCaptureSession::IsSupported(), "Check screen capture support")? {
        return Err(unavailable("Windows screen capture is unavailable"));
    }
    let display = display::resolve(&selected.key)?;
    let interop = stage(core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>(),
        "Get the display capture API")?;
    let item: GraphicsCaptureItem = stage(unsafe { interop.CreateForMonitor(display.handle) }, "Select the display to capture")?;
    let size = stage(item.Size(), "Read the display capture size")?;
    if display.size()? != size {
        return Err(unavailable("The monitor physical geometry does not match its capture size"));
    }
    let adapter = stage(unsafe { display.adapter.GetDesc1() }, "Read the capture adapter")?.AdapterLuid;
    if display::AdapterId::from(adapter) != video.adapter || display.bounds != video.source_bounds {
        return Err(unavailable("The primary display geometry or adapter changed during startup"));
    }
    let device = video.device.clone();
    let (capture, color, fallback) = wgc::start_monitor(item, &device, size, display.hdr, display.sdr_white.is_some(), borderless, selected.id, 1, worker.pipeline_notify(), Some(worker))?;
    report_conversion(worker, selected.id, color, display.sdr_white, None);
    let completion = super::gpu_completion::Owner::new(worker.pipeline_notify());
    let painter = pixels::Painter::new(&device)?;
    let still_budget = Arc::new(readback::Budget::default());
    let mut images = Resources::new(&device, &painter, size, color, display.sdr_white, &still_budget)?;
    images.thumbnails.completion = Some(completion.clone());
    images.native.cpu.connect_notifications(worker.pipeline_notify());
    counters.native_texture_bytes_peak = images.native.allocation_bytes();
    counters.still_cpu_bytes_reserved_peak = images.native.cpu_allocation_bytes();
    let mode = metadata(&display, selected, GeometryEpoch(1), CaptureEpoch(1), &capture, color, fallback, true);
    let output = Output::from_native(&display)?;
    epochs.push(mode.clone());
    video.geometry_updates.send(Some(mode.geometry));
    topology.capture(mode.clone());
    let mut converter = gpu::Converter::new(&device, video.encoding)?;
    converter.completion = Some(completion.clone());
    let mut readbacks = readback::Readbacks::new(Arc::clone(&still_budget));
    readbacks.completion = Some(completion.clone());
    let (stills, observations) = stills::Stills::new(rows, still_budget);
    stills.connect_notifications(worker.pipeline_notify());
    report_video_ready(worker, selected.id, video.encoding, video.rejected);
    let input_prefix = worker.pipeline_notify().connect_capture_prefix(selected.id)
        .ok_or_else(|| unavailable("Connect the capture admission input"))?;
    ready.try_send(Ready { capture: mode.clone(), stills })
        .map_err(|_| unavailable("The capture coordinator is unavailable"))?;
    Ok(CaptureOwner {
        input_prefix, media,
        completion, #[cfg(test)] pipeline: None, retirement: None, retirement_suspends: SuspendWatch::new(worker.suspend_marks()),
        format: FormatState::default(),
        native_capture: Some(capture), retiring_capture: None,
        observations,
        readbacks,
        video: VideoFeed {
            #[cfg(feature = "dev-log")]
            diagnostics: super::video_diagnostics::Timings::new("video_capture_timing"),
            target: video, worker, suspends: SuspendWatch::new(worker.suspend_marks()),
            converter: Some(converter), pending: None,
            pressure: PressureLog::default() },
        output, mode, images: ResourceSlot(Some(images)), painter, device, interop,
        selected, worker, #[cfg(test)] frame_policy, topology, borderless, png, counters, epochs,
        reopen_after: None, reconfiguring: false, frozen_final: None,
        #[cfg(test)] replacement_hook: None,
    })
}

struct CompletionGuard<'a> { owner: std::rc::Rc<super::gpu_completion::Owner>, worker: &'a WorkerSession }
impl Drop for CompletionGuard<'_> {
    fn drop(&mut self) {
        if self.owner.has_pending() {
            // Normal Stop already closed admission; panic/error must do so too.
            self.worker.request_stop();
            self.owner.drain();
        }
    }
}

/// The capture owner of one monitor: its WGC capture, its images and stills,
/// and its side of the video pipeline.
///
/// Fields drop in declaration order, the order in which these resources were
/// released when they were locals of `capture`: the format request first, the
/// device and the capture interop last.
struct CaptureOwner<'a> {
    input_prefix: super::pipeline::InputPrefix,
    retirement: Option<Instant>,
    retirement_suspends: SuspendWatch,
    #[cfg(test)]
    pipeline: Option<super::pipeline::Owner>,
    completion: std::rc::Rc<super::gpu_completion::Owner>,
    format: FormatState,
    native_capture: Option<wgc::Capture>,
    retiring_capture: Option<wgc::Capture>,
    observations: stills::Stills,
    readbacks: readback::Readbacks,
    video: VideoFeed<'a>,
    /// The topology output the capture follows.
    output: Output,
    mode: MonitorCapture,
    images: ResourceSlot,
    painter: pixels::Painter,
    device: ID3D11Device,
    interop: IGraphicsCaptureItemInterop,
    selected: &'a SelectedMonitor,
    worker: &'a WorkerSession,
    #[cfg(test)] frame_policy: &'a FramePolicy,
    media: super::context::MediaPolicy,
    topology: &'a display::topology::Topology,
    borderless: bool,
    png: &'a still_png::Inbox,
    counters: &'a mut CaptureCounters,
    epochs: &'a mut Vec<MonitorCapture>,
    /// The QPC at which the capture item closed, until capture resumes.
    reopen_after: Option<QpcTick>,
    /// A format request for a changed output is in progress.
    reconfiguring: bool,
    /// At a pause: its boundary, and whether capture was available then.
    frozen_final: Option<(AdmissionBoundary, bool)>,
    #[cfg(test)] replacement_hook: Option<Box<dyn FnOnce()>>,
}

/// The capture owner's format request to the video owner (VID-9).
#[derive(Default)]
struct FormatState {
    pending: Option<PendingFormat>,
    /// The last reply found the monitor missing.
    requested_missing: bool,
    /// The topology snapshot a reply rejected: it is not requested again.
    rejected_snapshot: Option<QpcTick>,
}

/// A request awaiting the video owner's reply.
struct PendingFormat {
    probe: Option<(encoder::Probe, encoder::ProbeInput)>,
    retired_raw_since: Option<Instant>,
    reply: Receiver<FormatReply>,
    /// The device its self-check pictures use; none for a missing monitor.
    probe_device: Option<ID3D11Device>,
}

/// The capture loop's pacing and the time admission state of its frames.
/// It lives as long as the loop.
struct Intake {
    interval: Duration,
    /// The earliest next dequeue.
    scheduled: Instant,
    sequence: u64,
    /// The WGC time of the last frame taken.
    last_source: Option<i64>,
    /// The QPC of the latest geometry change: earlier content is rejected.
    geometry_after: Option<QpcTick>,
    next_device_check: Instant,
    log: AdmissionLog,
}

impl Intake {
    fn new(worker: &WorkerSession) -> Self {
        Self {
            interval: capture_interval(worker), scheduled: Instant::now(), sequence: 0,
            last_source: None, geometry_after: None,
            next_device_check: Instant::now(), log: AdmissionLog::default(),
        }
    }
}

/// A dequeued frame that passed time admission.
struct Admitted {
    /// The admission at the frame's receipt.
    receipt: Receipt,
    wgc_time_100ns: i64,
    source_time: SessionTimeUs,
    /// The frame's receipt: max(dequeue, source).
    recv_time: SessionTimeUs,
}

enum PauseStage {
    Draining(StillDrain),
    Retiring { until: Instant, suspends: SuspendWatch },
    AwaitReopen,
}

enum PausePoll { Wait(Option<Instant>), Resumed(RecordingStart), Stopped }

enum MonitorPass { Capturing(CaptureState), Stopping(StopDrain) }

struct StopDrain {
    prefix: AdmissionBoundary,
    cutoff: AdmissionBoundary,
    stills: StillDrain,
}

struct CaptureState {
    start: RecordingStart,
    intake: Intake,
    retained: Vec<(AdmissionEpoch, crate::package::revocation::timeline::Bounds)>,
    pause: Option<(AdmissionBoundary, PauseStage)>,
}

enum CapturePoll {
    Closed(Option<AdmissionBoundary>),
    Ready,
    Wait(Option<Instant>),
}

impl CaptureOwner<'_> {
    fn poll_capture(&mut self, state: &mut CaptureState) -> Result<CapturePoll, ProbeError> {
        #[cfg(test)]
        if let Some(pipeline) = &self.pipeline { pipeline.service(); }
        if let Some((cutoff, stage)) = &mut state.pause {
            return match self.poll_pause(*cutoff, stage, state.start.clock)? {
                PausePoll::Stopped => Ok(CapturePoll::Closed(Some(*cutoff))),
                PausePoll::Resumed(start) => {
                    state.start = start;
                    state.pause = None;
                    state.intake.scheduled = Instant::now();
                    Ok(CapturePoll::Ready)
                }
                PausePoll::Wait(deadline) => Ok(CapturePoll::Wait(deadline)),
            };
        }
        self.observations.receive_inputs();
        self.completion.service()?;
        self.update_retirement()?;
        let start = state.start;
        if let Some(cutoff) = self.input_prefix.epoch_cutoff(start.boundary, "Capture admission changed without closure")? {
            if self.input_prefix.pending(cutoff) {
                state.pause = Some((cutoff, self.begin_pause(cutoff)));
                return Ok(CapturePoll::Ready);
            }
            return Ok(CapturePoll::Closed(Some(cutoff)));
        }
        let qpc = clock::qpc()?;
        if qpc < start.boundary.qpc { return Err(unavailable("QPC moved backward before the opening boundary")); }
        let open = Receipt { clock: start.clock, qpc, boundary: start.boundary, tick_anchor: None };
        self.poll_open(open, start.elevated, &mut state.intake, &mut state.retained)
    }

    /// Service this monitor once. The caller owns the wait between passes.
    fn poll_open(&mut self, open: Receipt, elevated: bool, intake: &mut Intake,
        retained: &mut Vec<(AdmissionEpoch, crate::package::revocation::timeline::Bounds)>,
    ) -> Result<CapturePoll, ProbeError> {
        #[cfg(feature = "dev-log")]
        let _iteration = self.video.diagnostics.span(super::video_diagnostics::Stage::CaptureIteration);
        #[cfg(feature = "dev-log")]
        super::gpu_diagnostics::poll();
        let now = Instant::now();
        self.check_device(intake, now)?;
        let now_session = open.clock.time(open.qpc)?;
        let mut next_source = open.boundary.time;
        if let Some(stamp) = intake.last_source {
            next_source = next_source.max(open.clock.wgc_time(stamp)?.min(now_session));
        }
        if let Some(qpc) = intake.geometry_after {
            next_source = next_source.max(open.clock.time(qpc)?);
        }
        retained.clear();
        self.observations.retained_sources(&self.images.native, retained);
        self.media.media_progress(open.boundary.epoch, next_source, retained);
        let snapshot = self.topology.snapshot();
        let latest = snapshot.as_ref().and_then(|snapshot| snapshot.output(&self.selected.key).map(|output| output.cloned()));
        let item_closed = self.native_capture.as_ref().is_some_and(wgc::Capture::item_closed);
        if item_closed || matches!(latest, Some(None)) && self.native_capture.is_some() {
            self.on_capture_lost(item_closed)?;
        }
        if self.retiring_capture.as_ref().is_some_and(wgc::Capture::frames_returned) {
            if let Some(old) = self.retiring_capture.take() { old.close()?; }
        }
        let active_geometry = self.on_format_reply(snapshot.as_deref(), latest.as_ref(), intake)?;
        let latest = if self.format.requested_missing && self.reopen_after.zip(snapshot.as_ref())
            .is_some_and(|(closed, snapshot)| snapshot.received <= closed)
        {
            Some(None)
        } else { latest };
        let present = latest.as_ref().and_then(Option::as_ref);
        let format_changed = present.is_some_and(|target| {
            self.native_capture.is_none() || self.reconfiguring || !same_format(&self.output, target)
        });
        let missing = self.native_capture.is_none();
        self.request_format(snapshot.as_deref(), present, format_changed, now_session)?;
        if missing || format_changed || self.format.pending.is_some() {
            self.serve_reconfiguring(now, now_session)?;
            return self.next_capture_wait(intake, &open, false);
        }
        let Some(size) = self.native_capture.as_ref().map(|capture| capture.size) else { return Ok(CapturePoll::Ready) };
        if active_geometry.is_none() && let Some(current) = present && self.output != *current {
            self.on_geometry_change(current, intake)?;
        }
        self.service_ready(open, elevated, now, now_session)?;
        // Drain admitted native frames even while the next WGC dequeue is paced.
        if !timed_video!(self.video.diagnostics, CapturePrepare,
            self.observations.prepare_capture(&self.device, &mut self.images.native,
                &mut self.readbacks, self.png, now))?
        {
            return self.next_capture_wait(intake, &open, false);
        }
        if Instant::now() < intake.scheduled {
            return self.next_capture_wait(intake, &open, true);
        }
        let Some(capture) = &mut self.native_capture else { return Ok(CapturePoll::Ready) };
        let Some(borrowed) = timed_video!(self.video.diagnostics, CaptureDequeue, capture.newest())? else {
            return self.next_capture_wait(intake, &open, false);
        };
        // Receipt is sampled by WGC at dequeue, before this admission check.
        self.counters.frames_dequeued = self.counters.frames_dequeued.saturating_add(1);
        let Ok(frame) = self.admit_frame(&borrowed, &open, intake)? else {
            self.counters.rejected_time_or_epoch = self.counters.rejected_time_or_epoch.saturating_add(1);
            borrowed.return_ready()?;
            return Ok(CapturePoll::Ready);
        };
        let Some(source) = self.input_prefix.capture_source(open.boundary.epoch).filter(|_| !self.worker.closing()) else {
            borrowed.return_ready()?;
            self.counters.rejected_time_or_epoch = self.counters.rejected_time_or_epoch.saturating_add(1);
            intake.scheduled = Instant::now() + intake.interval;
            return Ok(CapturePoll::Ready);
        };
        let binding = if source == crate::package::metadata::SelectedSourceKind::Elevated {
            let at = open.clock.time(clock::qpc()?)?;
            let Some(binding) = self.media.latest().elevated().filter(|v| v.capture_visit_at(open.boundary.epoch, frame.source_time, at)) else {
                self.counters.rejected_approval = self.counters.rejected_approval.saturating_add(1);
                intake.log.reject_approval(|| "elevated visit unavailable".to_owned());
                borrowed.return_ready()?;
                intake.scheduled = Instant::now() + intake.interval;
                return Ok(CapturePoll::Ready);
            };
            Some(binding.clone())
        } else { None };
        timed_video!(self.video.diagnostics, CaptureTake,
            self.take_frame(borrowed, frame, source, binding, size, Instant::now(), intake))?;
        Ok(CapturePoll::Ready)
    }

    /// One service pass shared by the capture loop and integration probes.
    fn service_ready(&mut self, open: Receipt, elevated: bool, now: Instant,
        now_session: SessionTimeUs) -> Result<(), ProbeError> {
        let epoch = open.boundary.epoch;
        if self.video.target.unavailable.load(Ordering::Acquire) {
            self.video.discard(self.counters);
            if self.video.discarded_copy_released()? { self.video.converter = None; }
        }
        if !elevated {
            timed_video!(self.video.diagnostics, CaptureStills, self.step_stills(epoch, now_session));
        }
        timed_video!(self.video.diagnostics, CaptureReadbacks, {
            self.readbacks.poll(&self.images.native, now)?;
            self.observations.work(&self.device, &self.images.native, &mut self.readbacks, self.png, now_session, now)?;
        });
        timed_video!(self.video.diagnostics, CaptureThumbnails, self.poll_thumbnails(epoch))?;
        timed_video!(self.video.diagnostics, CaptureDeliver,
            self.video.deliver(&open, &self.images.native, Instant::now(), self.counters))?;
        if elevated {
            timed_video!(self.video.diagnostics, CaptureStills, self.step_stills(epoch, now_session));
        }
        Ok(())
    }

    fn update_retirement(&mut self) -> Result<(), ProbeError> {
        let slept = self.retirement_suspends.slept(self.worker.suspend_marks());
        if self.completion.retiring() {
            let until = self.retirement.get_or_insert_with(|| Instant::now() + CONVERSION_DEADLINE);
            if slept { *until = Instant::now() + CONVERSION_DEADLINE; }
            if Instant::now() >= *until { return Err(unavailable("The retired GPU generation did not complete")); }
        } else { self.retirement = None; }
        Ok(())
    }

    fn next_capture_wait(&mut self, intake: &Intake, open: &Receipt, pacing: bool) -> Result<CapturePoll, ProbeError> {
        self.update_retirement()?;
        let session = open.clock.time(clock::qpc()?)?;
        let now = Instant::now();
        let mut deadline = if self.native_capture.is_none() || self.reconfiguring || self.format.pending.is_some() {
            self.observations.retirement_deadline(self.png)
        } else { self.observations.next_deadline(session, now, self.png) };
        let mut offer = |at: Instant| { deadline = Some(deadline.map_or(at, |old| old.min(at))); };
        if pacing { offer(intake.scheduled); }
        if let Some(at) = self.retirement { offer(at); }
        if self.native_capture.is_some() { offer(intake.next_device_check); }
        if let Some(pending) = &self.video.pending { offer(pending.deadline); }
        if let Some(at) = self.readbacks.deadline() { offer(at); }
        if let Some(pending) = &self.format.pending {
            if let Some((_, probe)) = &pending.probe { offer(probe.deadline); }
            if let Some(at) = pending.retired_raw_since { offer(at + still_png::PROGRESS_WAIT); }
        }
        drop(offer);
        Ok(CapturePoll::Wait(deadline))
    }

    fn begin_stop(&mut self, prefix: AdmissionBoundary) -> StopDrain {
        self.video.end_loop();
        let cutoff = self.input_prefix.stop_receipt().unwrap_or(prefix);
        let available = self.frozen_final.filter(|(boundary, _)| *boundary == prefix).map_or_else(
            || self.native_capture.as_ref().is_some_and(|capture| !capture.item_closed()) && !self.reconfiguring,
            |(_, available)| available,
        );
        self.observations.finish_boundary(prefix, cutoff, &self.images.native.history, &self.mode, true, available);
        StopDrain { prefix, cutoff, stills: StillDrain::new() }
    }

    fn poll_stop(&mut self, drain: &StopDrain) -> Result<CapturePoll, ProbeError> {
        #[cfg(test)]
        if let Some(pipeline) = &self.pipeline { pipeline.service(); }
        if let Some(next) = drain.stills.poll(&mut self.input_prefix, self.worker, drain.prefix, drain.cutoff, true, self.media.latest(), &self.mode,
            &self.device, &self.images.native, &mut self.observations, &mut self.readbacks, self.png)? {
            return Ok(CapturePoll::Wait(Some(next)));
        }
        drain.stills.finish(&self.observations, self.selected.id, drain.cutoff, true);
        Ok(CapturePoll::Closed(Some(drain.prefix)))
    }

    #[cfg(test)]
    fn finish(mut self, result: Result<Option<AdmissionBoundary>, ProbeError>) -> Result<Option<AdmissionBoundary>, ProbeError> {
        let result = result.and_then(|boundary| {
            if let Some(prefix) = boundary {
                let drain = self.begin_stop(prefix);
                while let CapturePoll::Wait(next) = self.poll_stop(&drain)? {
                    wait_pipeline(self.pipeline.as_ref(), next);
                }
            }
            Ok(boundary)
        });
        self.close_capture(result)
    }

    fn close_capture(mut self, result: Result<Option<AdmissionBoundary>, ProbeError>) -> Result<Option<AdmissionBoundary>, ProbeError> {
        // The video owner may still drain these channels after capture stops.
        devlog!("capture", "capture_exit monitor={} observations={:?} evidence={:?}",
            self.selected.id.0, self.video.target.send.counts(), self.video.target.evidence.counts());
        devlog!("capture", "capture_exit monitor={} geometry={:?} reconfigure={:?} probes={:?}",
            self.selected.id.0, self.video.target.geometry_updates.counts(),
            self.video.target.reconfigure.counts(), self.video.target.probes.counts());
        self.video.end_loop();
        if self.images.0.is_none() {
            // A replacement allocation failed after releasing the old pool.
            // There are no native resources on which to perform a final drain.
            self.readbacks.close(readback::Rejected::CaptureFailed);
            let error = result.err().unwrap_or_else(|| unavailable("Capture resources are unavailable during finalization"));
            self.worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
            if let Some(capture) = self.native_capture.take() { let _ = capture.close(); }
            return Err(error);
        }
        (self.counters.still_readbacks_completed, self.counters.still_readback_max_us, self.counters.still_map_copy_max_us) = self.readbacks.budget().statistics();
        self.observations.sample_occupancy(&self.images.native);
        self.observations.flush_diagnostics();
        self.images.native.flush_diagnostics();
        self.counters.still_buffer = self.observations.counters.clone();
        devlog!("still_buffer", "final monitor={} counters={:?} readbacks={} readback_max_us={}",
            self.selected.id.0, self.counters.still_buffer, self.counters.still_readbacks_completed, self.counters.still_readback_max_us);
        self.readbacks.close(if result.is_ok() { readback::Rejected::Closed } else { readback::Rejected::CaptureFailed });
        // Report before terminal retirement, so the controller can finish with
        // failure while a hung driver remains owned by this recording worker.
        if let Err(error) = &result {
            self.worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
        }
        let close = self.native_capture.take().or_else(|| self.retiring_capture.take()).map_or(Ok(()), wgc::Capture::close);
        result.and_then(|result| close.map(|()| result))
    }

    fn begin_pause(&mut self, cutoff: AdmissionBoundary) -> PauseStage {
        self.frozen_final = Some((cutoff, self.native_capture.as_ref().is_some_and(|capture| !capture.item_closed())
            && !self.reconfiguring));
        self.video.discard(self.counters);
        self.images.thumbnails.cancel();
        self.observations.finish_boundary(cutoff, cutoff, &self.images.native.history, &self.mode, false, false);
        PauseStage::Draining(StillDrain::new())
    }

    fn poll_pause(&mut self, cutoff: AdmissionBoundary, stage: &mut PauseStage, clock: crate::protocol::ClockOrigin) -> Result<PausePoll, ProbeError> {
        if let PauseStage::Draining(drain) = stage {
            if let Some(next) = drain.poll(&mut self.input_prefix, self.worker, cutoff, cutoff, false, self.media.latest(), &self.mode, &self.device,
                &self.images.native, &mut self.observations, &mut self.readbacks, self.png)? {
                return Ok(PausePoll::Wait(Some(next)));
            }
            drain.finish(&self.observations, self.selected.id, cutoff, false);
            if self.input_prefix.pending(cutoff) { self.observations.advance_boundary(cutoff.time); }
            self.observations.flush_diagnostics();
            self.readbacks.flush_diagnostics();
            self.images.native.flush_diagnostics();
            *stage = PauseStage::Retiring { until: Instant::now() + CONVERSION_DEADLINE,
                suspends: SuspendWatch::new(self.worker.suspend_marks()) };
        }
        if let PauseStage::Retiring { until, suspends } = stage {
            self.completion.service()?;
            if self.completion.has_pending() || !self.video.discarded_copy_released()? {
                if suspends.slept(self.worker.suspend_marks()) { *until = Instant::now() + CONVERSION_DEADLINE; }
                if Instant::now() >= *until { return Err(unavailable("The destination GPU retirement timed out")); }
                return Ok(PausePoll::Wait(Some(*until)));
            }
            self.worker.finish_pause(cutoff, PauseProducer::Capture(self.selected.id));
            *stage = PauseStage::AwaitReopen;
        }
        #[cfg(test)]
        if let Some(pipeline) = &self.pipeline { pipeline.service(); }
        self.observations.receive_inputs();
        let Some(reopened) = self.input_prefix.try_reopen(cutoff, clock)? else { return Ok(PausePoll::Wait(None)) };
        let Some(opened) = reopened else { return Ok(PausePoll::Stopped) };
        self.frozen_final = None;
        self.images.native.clear_history();
        self.images.thumbnails = pixels::Thumbnails::new(&self.device, &self.painter)?;
        self.images.thumbnails.completion = Some(self.completion.clone());
        self.observations.arm_start(opened.boundary, self.mode.geometry.id);
        Ok(PausePoll::Resumed(opened))
    }

    fn check_device(&mut self, intake: &mut Intake, now: Instant) -> Result<(), ProbeError> {
        if self.native_capture.is_some() && (now >= intake.next_device_check
            || self.native_capture.as_ref().is_some_and(wgc::Capture::item_closed))
        {
            stage(unsafe { self.device.GetDeviceRemovedReason() }, "Check the monitor GPU device")?;
            intake.next_device_check = now + DEVICE_CHECK_INTERVAL;
        }
        Ok(())
    }

    /// The capture item closed or the monitor left the topology: capture
    /// stops under a new geometry epoch until the monitor is requested again.
    fn on_capture_lost(&mut self, item_closed: bool) -> Result<(), ProbeError> {
        if item_closed { self.reopen_after = Some(clock::qpc()?); }
        self.mode.geometry.id.epoch = next_geometry(self.mode.geometry.id.epoch)?;
        self.video.target.geometry_updates.send(None);
        self.topology.missing(self.mode.geometry.id);
        self.retiring_capture = self.native_capture.take();
        self.observations.geometry_changed(self.mode.geometry.id, &self.images.native.history);
        self.video.discard(self.counters);
        self.images.thumbnails.cancel();
        if self.video.discarded_copy_released()? { self.video.converter = None; }
        self.reconfiguring = false;
        Ok(())
    }

    /// Take the video owner's reply to a pending format request. Returns the
    /// QPC of the geometry change once the new output is captured.
    fn on_format_reply(
        &mut self, snapshot: Option<&Snapshot>, latest: Option<&Option<Output>>, intake: &mut Intake,
    ) -> Result<Option<QpcTick>, ProbeError> {
        let Some(pending) = &mut self.format.pending else { return Ok(None) };
        // Keep the old device/pools until their admitted still work finishes.
        if !self.observations.drained() || self.readbacks.has_pending() || self.completion.has_pending()
            || !self.video.discarded_copy_released()? { return Ok(None); }
        // Old unconfirmed history is no longer selectable in the new epoch.
        // Wait for cancelled PNG owners as well before admitting a second pool.
        self.observations.sample_occupancy(&self.images.native);
        self.images.native.clear_history();
        if self.images.native.cpu.used() != 0 {
            #[cfg(feature = "dev-log")]
            self.observations.retired_owner_wait(self.images.native.cpu.used());
            let since = pending.retired_raw_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= still_png::PROGRESS_WAIT {
                return Err(unavailable("The retired still buffer owner did not release its pixels for 15 seconds"));
            }
            return Ok(None);
        }
        // The capture owner alone dequeues. While a format request is pending
        // no new lease can appear after this check. Final release wakes WGC.
        if self.retiring_capture.is_some() || self.native_capture.as_ref().is_some_and(|capture| !capture.frames_returned()) {
            return Ok(None);
        }
        let reply = match pending.reply.try_recv() {
            Ok(reply) => reply,
            Err(TryRecvError::Empty) => return Ok(None),
            Err(TryRecvError::Disconnected) => {
                if !self.video.target.unavailable.load(Ordering::Acquire) {
                    return Err(unavailable("The monitor's video format owner is unavailable"));
                }
                self.format.pending = None;
                return Ok(None);
            }
        };
        self.format.pending = None;
        let received = snapshot.map(|snapshot| snapshot.received);
        match reply {
            FormatReply::Ready { device, encoding, output } => {
                self.format.requested_missing = false;
                let active = if latest.is_some_and(|current| current.as_ref() == Some(&output))
                    && !self.native_capture.as_ref().is_some_and(wgc::Capture::item_closed)
                {
                    self.activate(device, encoding, output, intake)?
                } else {
                    None
                };
                if active.is_none() {
                    self.format.rejected_snapshot = received;
                }
                Ok(active)
            }
            FormatReply::Missing => {
                devlog!("video", "format reply m{} Missing: the monitor has no output or device", self.mode.geometry.id.monitor.0);
                self.format.requested_missing = true;
                Ok(None)
            }
            FormatReply::ChangedAgain => {
                devlog!("video", "format reply m{} ChangedAgain", self.mode.geometry.id.monitor.0);
                self.format.rejected_snapshot = received;
                Ok(None)
            }
        }
    }

    /// Capture the output a ready reply configured, on the reply's device
    /// unless the Windows monitor item is unchanged. A failed read proves
    /// nothing about the monitor: the request is retried on the next topology
    /// tick (VID-9).
    fn activate(
        &mut self, configured: ID3D11Device, encoding: Option<gpu::Encoding>, target: Output, intake: &mut Intake,
    ) -> Result<Option<QpcTick>, ProbeError> {
        let Some(actual) = display::resolve_matching(&self.selected.key, &target) else { return Ok(None) };
        let next = next_geometry(self.mode.geometry.id.epoch)?;
        let epoch = next_capture(self.mode.capture_epoch)?;
        let size = actual.size()?;
        let same_item = self.native_capture.is_some() && self.output.same_item(&target);
        if !same_item {
            if let Some(old) = self.native_capture.take() { old.close()?; }
            self.observations.expire_native_epoch();
            self.readbacks.cancel_epoch(readback::Rejected::EpochMismatch);
            self.device = configured;
            self.painter = pixels::Painter::new(&self.device)?;
        }
        let (capture, color, fallback) = if same_item {
            let mut capture = self.native_capture.take()
                .ok_or_else(|| unavailable("The existing monitor capture item is unavailable"))?;
            let (color, fallback) = capture.reconfigure(size, actual.hdr, actual.sdr_white.is_some())?;
            (capture, color, fallback)
        } else {
            let item: GraphicsCaptureItem = stage(unsafe { self.interop.CreateForMonitor(actual.handle) },
                "Create the returned monitor capture item")?;
            wgc::start_monitor(item, &self.device, size, actual.hdr, actual.sdr_white.is_some(), self.borderless, self.selected.id, u64::from(epoch.0), self.worker.pipeline_notify(), Some(self.worker))?
        };
        self.mode = metadata(&actual, self.selected, next, epoch, &capture, color, fallback, encoding.is_some());
        report_conversion(self.worker, self.selected.id, color, actual.sdr_white, Some(&mut self.input_prefix));
        if same_item {
            self.observations.expire_native_epoch();
            self.readbacks.cancel_epoch(readback::Rejected::EpochMismatch);
        }
        self.replace_resources(size, color, actual.sdr_white, encoding)?;
        self.native_capture = Some(capture);
        self.output = target;
        self.video.discard(self.counters);
        intake.last_source = None;
        let changed = clock::qpc()?;
        intake.geometry_after = Some(changed);
        self.observations.geometry_changed(self.mode.geometry.id, &self.images.native.history);
        self.epochs.push(self.mode.clone());
        self.video.target.geometry_updates.send(Some(self.mode.geometry));
        self.topology.capture(self.mode.clone());
        self.counters.native_texture_bytes_peak = self.counters.native_texture_bytes_peak.max(self.images.native.allocation_bytes());
        self.counters.still_cpu_bytes_reserved_peak = self.counters.still_cpu_bytes_reserved_peak.max(self.images.native.cpu_allocation_bytes());
        self.reconfiguring = false;
        self.reopen_after = None;
        Ok(Some(changed))
    }

    /// Replace the retired resource pool before activating the next format.
    fn replace_resources(&mut self, size: SizeInt32, color: CaptureColor,
        white: Option<std::num::NonZeroU32>, encoding: Option<gpu::Encoding>) -> Result<(), ProbeError> {
        // No second GPU4/RAM20 pool: all old consumers/registrations have
        // retired before activation. Allocation failure is already terminal.
        drop(self.images.0.take());
        #[cfg(test)]
        if let Some(hook) = self.replacement_hook.take() { hook(); }
        let mut images = Resources::new(&self.device, &self.painter, size, color, white, self.readbacks.budget())?;
        images.thumbnails.completion = Some(self.completion.clone());
        images.native.cpu.connect_notifications(self.worker.pipeline_notify());
        self.images = ResourceSlot(Some(images));
        self.video.converter = encoding.map(|encoding| gpu::Converter::new(&self.device, encoding)).transpose()?;
        if let Some(converter) = &mut self.video.converter {
            converter.completion = Some(self.completion.clone());
            converter.downloads = self.readbacks.downloads.clone();
        }
        Ok(())
    }

    /// Ask the video owner for the missing monitor or a changed output,
    /// unless a request is pending or a reply rejected this snapshot.
    fn request_format(
        &mut self, snapshot: Option<&Snapshot>, present: Option<&Output>, format_changed: bool, now_session: SessionTimeUs,
    ) -> Result<(), ProbeError> {
        let needs_missing = self.native_capture.is_none() && !self.format.requested_missing;
        let received = snapshot.map(|snapshot| snapshot.received);
        if self.format.pending.is_some() || !(needs_missing || format_changed)
            || received.is_some_and(|received| self.format.rejected_snapshot == Some(received))
        {
            return Ok(());
        }
        let target = if needs_missing { None } else { present.cloned() };
        // A new adapter's device is created here, by the owner of its
        // immediate context. A failed read is retried on the next topology snapshot.
        let request_device = match &target {
            None => Some(None),
            Some(target) if self.native_capture.is_some() && self.output.same_item(target) => Some(Some(self.device.clone())),
            Some(target) => display::resolve(&target.key).ok()
                .and_then(|actual| capture_device(&actual.adapter).ok()).map(Some),
        };
        let (reply, result) = sync_channel(1);
        let sent = request_device.clone()
            .map(|device| self.video.target.reconfigure.send_counted(FormatRequest { at: now_session, output: target, device, reply }, |_| ()));
        match sent {
            None => self.format.rejected_snapshot = received,
            Some(super::pipeline::channel::Delivery::Queued | super::pipeline::channel::Delivery::Evicted(())) => {
                self.format.pending = Some(PendingFormat { probe: None, retired_raw_since: None, reply: result, probe_device: request_device.flatten() });
                if !needs_missing && !self.reconfiguring {
                    self.video.target.geometry_updates.send(None);
                    self.topology.reconfiguring(self.mode.geometry.id);
                    self.reconfiguring = true;
                }
                self.video.discard(self.counters);
                self.images.thumbnails.cancel();
            }
            Some(super::pipeline::channel::Delivery::Closed) => return Err(unavailable("The video format owner closed unexpectedly")),
        }
        Ok(())
    }

    /// While the monitor is missing or reconfiguring, the stills keep working
    /// and the video owner's self-check pictures are converted here (VID-12).
    fn serve_reconfiguring(&mut self, now: Instant, now_session: SessionTimeUs) -> Result<(), ProbeError> {
        if let Some(pending) = &mut self.format.pending && let Some(device) = &pending.probe_device {
            if pending.probe.is_none() && self.completion.available(super::gpu_completion::Kind::Conversion) {
                let mut newest = None;
                for _ in 0..super::pipeline::channel::CAPACITY {
                    let Ok(probe) = self.video.target.probes.try_recv() else { break };
                    newest = Some(probe);
                }
                if let Some(probe) = newest {
                    match encoder::ProbeInput::start(device, probe.encoding, Some(self.completion.clone()), self.readbacks.downloads.clone()) {
                        Ok(input) => pending.probe = Some((probe, input)),
                        Err(error) => { let _ = probe.reply.try_send(Err(error)); }
                    }
                }
            }
            if let Some((probe, input)) = &mut pending.probe {
                if let Some(result) = input.poll().transpose() {
                    let _ = probe.reply.try_send(result);
                    pending.probe = None;
                }
            }
        }
        self.observations.prepare_epoch_end(&self.images.native.history);
        self.readbacks.poll(&self.images.native, now)?;
        self.observations.work(&self.device, &self.images.native, &mut self.readbacks, self.png, now_session, now)?;
        self.observations.advance_idle(now_session);
        Ok(())
    }

    /// A new geometry epoch for a changed position, DPI or refresh: the pixel
    /// size and format are unchanged.
    fn on_geometry_change(&mut self, current: &Output, intake: &mut Intake) -> Result<(), ProbeError> {
        let changed = clock::qpc()?;
        self.mode.geometry = MonitorGeometry {
            id: GeometryId { monitor: self.selected.id, epoch: next_geometry(self.mode.geometry.id.epoch)? },
            bounds: current.bounds, dpi_x: current.dpi_x, dpi_y: current.dpi_y,
        };
        self.mode.refresh_numerator = current.refresh.map(|refresh| refresh.0);
        self.mode.refresh_denominator = current.refresh.map(|refresh| refresh.1);
        self.mode.primary = current.primary;
        self.mode.unavailable = current.unavailable.clone();
        self.epochs.push(self.mode.clone());
        self.video.target.geometry_updates.send(Some(self.mode.geometry));
        self.topology.capture(self.mode.clone());
        self.output = current.clone();
        intake.geometry_after = Some(changed);
        // Discard the pending conversion of the old geometry.
        self.video.discard_conversion(self.counters);
        self.observations.geometry_changed(self.mode.geometry.id, &self.images.native.history);
        Ok(())
    }

    fn step_stills(&mut self, epoch: AdmissionEpoch, now_session: SessionTimeUs) {
        self.observations.step(&self.images.native.history, &self.mode, self.media.latest(), self.worker.config(), epoch, now_session);
    }

    /// Record finished thumbnails. A changed frame of this geometry and epoch
    /// is a still candidate, and a clear change marks its slot as changed late.
    fn poll_thumbnails(&mut self, epoch: AdmissionEpoch) -> Result<(), ProbeError> {
        let images: &mut Resources = &mut self.images;
        while let Some((frame, change)) = images.thumbnails.poll(images.native.context())? {
            images.native.record_change(frame, change);
            if let Some((selection, _)) = &self.observations.selection {
                selection.send(super::readback_selection::Message::Change(frame, change));
            }
            if change.is_some_and(|score| score > 0.0) && let Some(lease) = images.native.lease(frame)
                && lease.metadata.covered() && lease.metadata.geometry.id == self.mode.geometry.id && lease.metadata.admission == epoch
            {
                self.observations.changed(lease.metadata);
            }
            if let Some(frame) = images.native.lease(frame)
                && change.is_some_and(|change| change > 0.002) && frame.metadata.geometry.id == self.mode.geometry.id
                && frame.metadata.covered() && frame.metadata.admission == epoch
            {
                slots::CaptureMark::Changed.send(&self.video.target.evidence, epoch, frame.metadata.source_t_us, self.counters);
            }
        }
        Ok(())
    }

    /// Time admission of a dequeued frame. A rejection is logged here; the
    /// caller counts it and returns the frame to WGC.
    fn admit_frame(
        &mut self, borrowed: &wgc::BorrowedFrame, open: &Receipt, intake: &mut Intake,
    ) -> Result<Result<Admitted, Reject>, ProbeError> {
        let received = borrowed.received();
        if self.input_prefix.epoch_cutoff(open.boundary, "Monitor capture changed admission during dequeue")?.is_some() {
            intake.log.reject(Reject::AdmissionClosed, || format!("received_qpc={}", received.0));
            return Ok(Err(Reject::AdmissionClosed));
        }
        let receipt = Receipt { qpc: received, ..*open };
        let wgc_time_100ns = borrowed.source_100ns();
        let clock = receipt.clock;
        let source_offset = clock.wgc_offset_100ns(wgc_time_100ns)?;
        let geometry_offset = intake.geometry_after.map(|at| clock.offset_100ns(at)).transpose()?;
        let last_source = intake.last_source;
        let detail = |source_time: Option<SessionTimeUs>, recv_time: Option<SessionTimeUs>| format!(
            "wgc_time_100ns={wgc_time_100ns} received_qpc={} boundary_qpc={} qpc_frequency={} source_offset_100ns={source_offset} \
             geometry_offset_100ns={geometry_offset:?} source_time_us={:?} recv_time_us={:?} source_minus_recv_us={:?} \
             last_source_100ns={last_source:?}",
            received.0, receipt.boundary.qpc.0, clock.qpc_frequency.0, source_time.map(|time| time.0),
            recv_time.map(|time| time.0), source_time.zip(recv_time).map(|(source, recv)| source.0 - recv.0));
        let reason = if received < receipt.boundary.qpc {
            Some(Reject::BeforeBoundary)
        } else if source_offset < 0 {
            Some(Reject::NegativeSource)
        } else if geometry_offset.is_some_and(|offset| source_offset < offset) {
            Some(Reject::BeforeGeometry)
        } else if last_source.is_some_and(|previous| wgc_time_100ns <= previous) {
            Some(Reject::NonMonotonic)
        } else {
            None
        };
        if let Some(reason) = reason {
            intake.log.reject(reason, || detail(clock.wgc_time(wgc_time_100ns).ok(), clock.time(received).ok()));
            return Ok(Err(reason));
        }
        let source_time = clock.wgc_time(wgc_time_100ns)?;
        let dequeued_time = clock.time(received)?;
        // WGC stamps a frame with its DWM present (vblank) time, which can
        // lead the dequeue by up to a refresh interval. The frame's receipt is
        // therefore max(dequeue, source), so source <= receipt holds (§6.5).
        // A lead beyond `MAX_PRESENT_LEAD_US` is not a present time and is rejected.
        let recv_time = dequeued_time.max(source_time);
        if source_time.0 - dequeued_time.0 > MAX_PRESENT_LEAD_US {
            intake.log.reject(Reject::SourceAfterReceipt, || detail(Some(source_time), Some(dequeued_time)));
            return Ok(Err(Reject::SourceAfterReceipt));
        }
        intake.log.accept(receipt.boundary.epoch, || detail(Some(source_time), Some(dequeued_time)));
        Ok(Ok(Admitted { receipt, wgc_time_100ns, source_time, recv_time }))
    }

    /// Copy out of WGC and publish within the original active source binding.
    fn take_frame(
        &mut self, borrowed: wgc::BorrowedFrame, frame: Admitted, capture_source: crate::package::metadata::SelectedSourceKind, approval: Option<FrameApproval>,
        size: SizeInt32, now: Instant, intake: &mut Intake,
    ) -> Result<(), ProbeError> {
        let images = &mut self.images;
        let copied = timed_video!(self.video.diagnostics, CaptureCopy,
            borrowed.with_texture(size, images.format,
                |source| images.native.copy(source, images.tone_map.as_ref())));
        let copied = copied?;
        borrowed.return_ready()?;
        intake.scheduled = now + intake.interval;
        let owned = match copied {
            Some(Some(owned)) => owned,
            Some(None) => {
                self.counters.native_pressure = self.counters.native_pressure.saturating_add(1);
                return Ok(());
            }
            None => {
                self.counters.mismatched_size = self.counters.mismatched_size.saturating_add(1);
                return Ok(());
            }
        };
        self.images.native.finish_copy(&owned, &self.painter, self.images.tone_map.as_ref())?;
        intake.last_source = Some(frame.wgc_time_100ns);
        intake.sequence = intake.sequence.checked_add(1).ok_or_else(|| unavailable("The monitor frame sequence overflowed"))?;
        let receipt = frame.receipt;
        let metadata = FrameMetadata {
            capture_source,
            id: FrameId { monitor: self.selected.id, epoch: self.mode.capture_epoch, sequence: FrameSequence(intake.sequence) },
            geometry: self.mode.geometry, admission: receipt.boundary.epoch,
            approval_generation: approval.as_ref().map(|grant| grant.generation), source_t_us: frame.source_time,
            coverage: approval.and_then(|grant| grant.coverage),
            recv_t_us: frame.recv_time,
            source_uncertainty_us: None, color: self.mode.conversion, extent: self.images.extent,
        };
        let publish_at = receipt.clock.time(clock::qpc()?)?;
        if !permit_m1_publication(&metadata, self.selected, receipt.boundary) || !metadata.covered()
            || self.input_prefix.capture_source(metadata.admission) != Some(metadata.capture_source) || self.worker.closing() {
            self.counters.rejected_approval = self.counters.rejected_approval.saturating_add(1);
            intake.log.reject_approval(|| "publication boundary or coverage".to_owned());
            return Ok(());
        }
        if metadata.elevated_visit().is_some() {
            let current = timed_video!(self.video.diagnostics, CapturePublicationApproval,
                self.media.latest().elevated());
            if !current.is_some_and(|visit| visit.owns(&metadata)
                && visit.capture_visit_at(metadata.admission, metadata.source_t_us, publish_at)) {
                self.counters.rejected_approval = self.counters.rejected_approval.saturating_add(1);
                intake.log.reject_approval(|| "elevated visit changed".to_owned());
                return Ok(());
            }
        } else {
            let bounds = crate::package::revocation::timeline::Bounds {
                earliest: metadata.source_t_us, latest: metadata.source_t_us,
            };
            if self.media.latest().bans.ordinary_prohibited(metadata.admission, bounds) {
                self.counters.rejected_approval = self.counters.rejected_approval.saturating_add(1);
                intake.log.reject_approval(|| "ordinary capture prohibited".to_owned());
                return Ok(());
            }
        }
        intake.log.approved();
        let previous = self.images.native.history.records.back().map(|record| record.metadata.id);
        let id = metadata.id;
        timed_video!(self.video.diagnostics, CapturePublish,
            self.images.publish(owned, metadata, &self.painter, &mut self.video, size, now, self.counters, &receipt))?;
        if let Some((selection, _)) = &self.observations.selection
            && let Some(frame) = self.images.native.history.records.back().filter(|record| record.metadata.id == id) {
            selection.send(super::readback_selection::Message::Frame { previous, metadata: frame.metadata.clone() });
            if frame.sampled_revision.is_some() { selection.send(super::readback_selection::Message::Change(id, frame.change)); }
        }
        let now_session = receipt.clock.time(receipt.qpc)?;
        self.step_stills(receipt.boundary.epoch, now_session);
        if !self.readbacks.has_pending() && self.images.native.cpu.available() {
            self.observations.queue_oldest_readback(&self.device, &mut self.images.native,
                &mut self.readbacks, self.png, Instant::now())?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn wait_pipeline(pipeline: Option<&super::pipeline::Owner>, deadline: Option<Instant>) {
    if let Some(pipeline) = pipeline { pipeline.wait(deadline); }
    else if let Some(at) = deadline { thread::park_timeout(at.saturating_duration_since(Instant::now())); }
    else { thread::park(); }
}

struct StillDrain {
    reported: std::cell::Cell<bool>,
    deadline: Instant,
}

impl StillDrain {
    fn new() -> Self {
        let now = Instant::now();
        Self { reported: std::cell::Cell::new(false), deadline: now + STILL_DRAIN_WAIT }
    }

    fn report(observations: &stills::Stills, update: super::controller::StillDrainUpdate) {
        if let Some(reports) = &observations.drain_reports {
            reports.send_merged(vec![update], |new, mut old| {
                old.append(new);
                *new = old;
            });
        }
    }

    fn finish(&self, observations: &stills::Stills, monitor: crate::protocol::MonitorId, cutoff: AdmissionBoundary, stopping: bool) {
        Self::report(observations, super::controller::StillDrainUpdate { monitor, cutoff, stopping, at: Instant::now(), finished: true });
    }

    fn poll(&self, boundaries: &mut super::pipeline::InputPrefix, worker: &WorkerSession, prefix: AdmissionBoundary, cutoff: AdmissionBoundary, stopping: bool,
        policy: &super::context::MediaSnapshot, mode: &MonitorCapture, device: &ID3D11Device, images: &native::NativeImages,
        observations: &mut stills::Stills, readbacks: &mut readback::Readbacks, png: &still_png::Inbox,
    ) -> Result<Option<Instant>, ProbeError> {
        let (certified, limits) = boundaries.drain_state(prefix)?;
        let limits = worker.capture_drain_limits(limits);
        let input_limit = if stopping { limits.stop } else { limits.segment };
        let input_deadline = input_limit.map_or(self.deadline, |at| at.min(self.deadline));
        let now = Instant::now();
        let input_expired = now >= input_deadline;
        let forced = limits.forced.is_some_and(|bound| now >= bound);
        observations.finish_input_prefix(prefix, &images.history, mode, policy, worker.config(),
            certified, input_expired || forced, stopping);
        if (certified || input_expired) && observations.drained() { observations.clear_watch(); return Ok(None); }
        if forced {
            observations.expire_drain(stopping);
            observations.work(device, images, readbacks, png, cutoff.time, now)?;
            return Ok(None);
        }
        let progress_deadline = observations.retirement_deadline(png);
        if worker.attempt_failed() && observations.watch.is_some() && progress_deadline.is_some_and(|at| now >= at) {
            observations.expire_drain(stopping);
            return Ok(None);
        }
        if let Some(at) = progress_deadline && !self.reported.get() {
            Self::report(observations, super::controller::StillDrainUpdate { monitor: mode.geometry.id.monitor, cutoff, stopping, at, finished: false });
            self.reported.set(true);
        }
        readbacks.poll(images, now)?;
        observations.work(device, images, readbacks, png, cutoff.time, now)?;
        // Input-prefix certification retains its original bound. Healthy still
        // draining has its own useful-progress bound, independent of video.
        // Work may have resolved synchronously during this pass. Recheck
        // before parking; no later producer event is promised in that case.
        if (certified || input_expired) && observations.drained() { observations.clear_watch(); return Ok(None); }
        let next = progress_deadline.filter(|at| *at > now).into_iter()
            .chain((!certified && !input_expired).then_some(input_deadline))
            .chain(limits.forced).chain(limits.finalization)
            .chain(readbacks.deadline()).min().unwrap_or(now);
        #[cfg(test)]
        if let Some(at) = progress_deadline { observations.fixture_before_drain_wait(input_deadline, at); }
        Ok(Some(next))
    }
}

fn permit_m1_publication(frame: &FrameMetadata, selected: &SelectedMonitor, admission: AdmissionBoundary) -> bool {
    frame.id.monitor == selected.id && frame.geometry.id.monitor == selected.id && frame.admission == admission.epoch
        && frame.source_t_us >= admission.time
}


/// Empty only during a terminal-on-error resource replacement. This keeps
/// existing resource consumers unchanged while releasing the old pool first.
struct ResourceSlot(Option<Resources>);
impl std::ops::Deref for ResourceSlot {
    type Target = Resources;
    fn deref(&self) -> &Resources { self.0.as_ref().expect("active capture resources") }
}
impl std::ops::DerefMut for ResourceSlot {
    fn deref_mut(&mut self) -> &mut Resources { self.0.as_mut().expect("active capture resources") }
}

struct Resources {
    native: native::NativeImages,
    thumbnails: pixels::Thumbnails,
    tone_map: Option<hdr::ToneMap>,
    extent: FrameExtent,
    format: DXGI_FORMAT,
}

impl Resources {
    fn publish(
        &mut self, owned: Texture, metadata: FrameMetadata, painter: &pixels::Painter, video: &mut VideoFeed<'_>,
        size: SizeInt32, now: Instant, counters: &mut CaptureCounters,
        open: &Receipt,
    ) -> Result<(), ProbeError> {
        if !metadata.covered() {
            counters.rejected_approval = counters.rejected_approval.saturating_add(1);
            return Ok(());
        }
        counters.captured = counters.captured.saturating_add(1);
        // Video has its own eligibility/slot gate. Queue its conversion before
        // the independent thumbnail analysis of this immutable native image.
        video.deliver(open, &self.native, Instant::now(), counters)?;
        video.submit(&owned, &metadata, size, now, counters)?;
        let sampled = self.thumbnails.submit(painter, self.native.context(), &owned, metadata.id)?;
        if !sampled {
            counters.thumbnail_pressure = counters.thumbnail_pressure.saturating_add(1);
        }
        let id = metadata.id;
        self.native.remember(owned, metadata);
        if !sampled {
            self.native.record_change(id, None);
        }
        Ok(())
    }

    fn new(
        device: &ID3D11Device, painter: &pixels::Painter, size: SizeInt32,
        color: CaptureColor, white: Option<std::num::NonZeroU32>, budget: &Arc<readback::Budget>,
    ) -> Result<Self, ProbeError> {
        let extent = FrameExtent::new(size.Width as u32, size.Height as u32)
            .ok_or_else(|| unavailable("The WGC source size is invalid"))?;
        let tone_map = if color == CaptureColor::HdrToneMappedToSdr {
            let white = white.ok_or_else(|| unavailable("The HDR monitor SDR white level is unavailable"))?;
            Some(hdr::ToneMap::new(device, painter, extent, white)?)
        } else {
            None
        };
        let format = if tone_map.is_some() { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        Ok(Self {
            native: native::NativeImages::new(device, extent, budget)?,
            thumbnails: pixels::Thumbnails::new(device, painter)?,
            tone_map, extent, format,
        })
    }
}

/// The capture owner's side of the video pipeline: the video owner's
/// target, converter and frame in conversion.
struct VideoFeed<'a> {
    #[cfg(feature = "dev-log")]
    diagnostics: std::rc::Rc<super::video_diagnostics::Timings>,
    target: &'a mut VideoTarget,
    worker: &'a WorkerSession,
    suspends: SuspendWatch,
    converter: Option<gpu::Converter>,
    pending: Option<PendingConversion>,
    pressure: PressureLog,
}

impl VideoFeed<'_> {
    fn submit(
        &mut self, owned: &Texture, metadata: &FrameMetadata, size: SizeInt32,
        now: Instant, counters: &mut CaptureCounters,
    ) -> Result<(), ProbeError> {
        if self.target.unavailable.load(Ordering::Acquire) { return Ok(()); }
        let Some(converter) = &mut self.converter else { return Ok(()) };
        convert(self.target, converter, &mut self.pending,
            owned, metadata, size, now, counters, &mut self.pressure.busy)
    }

    /// Hand a finished conversion to the video worker; a frame not delivered
    /// is counted. Source time and the original visit cutoff survive conversion.
    fn deliver(
        &mut self, open: &Receipt, native: &native::NativeImages,
        now: Instant, counters: &mut CaptureCounters,
    ) -> Result<(), ProbeError> {
        // Every delivery route adjusts sleep BEFORE any timeout decision.
        let expired = conversion_expired(self.pending.as_mut().map(|pending| &mut pending.deadline),
            &mut self.suspends, self.worker.suspend_marks(), now);
        let Some(converter) = &mut self.converter else { return Ok(()) };
        let Some(PendingConversion { sample, metadata, .. }) = &self.pending else { return Ok(()) };
        if !converter.ready(sample)? {
            if expired {
                return Err(unavailable(CONVERSION_TIMED_OUT));
            }
            return Ok(());
        }
        let available = open.clock.time(clock::qpc()?)?;
        let eligible = metadata.admission == open.boundary.epoch && metadata.covered();
        #[cfg(feature = "dev-log")]
        self.diagnostics.record(super::video_diagnostics::Stage::ReadyToDeliver, sample.timing.ready_age());
        let input = if eligible {
            timed_video!(self.diagnostics, EncoderInput, converter.input(sample))?
        } else { None };
        if let Some(input) = input {
            let frame = video::Observation { withdrawn: false, input, metadata: metadata.clone(), available, change: native.change(metadata.id) };
            match timed_video!(self.diagnostics, SendInput, self.target.send.send_counted(frame, |old| (old.metadata.admission, old.metadata.source_t_us))) {
                super::pipeline::channel::Delivery::Queued => {
                    #[cfg(all(test, feature = "dev-log"))]
                    integration_tests::joint::send_outcome(0);
                }
                super::pipeline::channel::Delivery::Evicted((epoch, displaced_time)) => {
                    #[cfg(all(test, feature = "dev-log"))]
                    integration_tests::joint::send_outcome(1);
                    self.pressure.queue_full.note(|| format!("displaced_source_t_us={}", displaced_time.0));
                    counters.video_pressure = counters.video_pressure.saturating_add(1);
                    slots::CaptureMark::Queue.send(&self.target.evidence, epoch, displaced_time, counters);
                }
                super::pipeline::channel::Delivery::Closed => {
                    #[cfg(all(test, feature = "dev-log"))]
                    integration_tests::joint::send_outcome(2);
                    counters.video_discarded = counters.video_discarded.saturating_add(1);
                }
            }
        } else if eligible && converter.completion.is_some() && !sample.copy_evicted.get() {
            // A driver may still defer a nonblocking Map. A new one-shot marker
            // is armed by input(); preserve the original frame and deadline.
            if expired { return Err(unavailable(CONVERSION_TIMED_OUT)); }
            return Ok(());
        } else if eligible {
            // The converted picture could not be read back as encoder input.
            self.pressure.no_input.note(|| format!("source_t_us={}", metadata.source_t_us.0));
            counters.video_pressure = counters.video_pressure.saturating_add(1);
            slots::CaptureMark::Conversion.send(&self.target.evidence, metadata.admission, metadata.source_t_us, counters);
        } else {
            counters.video_discarded = counters.video_discarded.saturating_add(1);
        }
        self.pending = None;
        Ok(())
    }

    fn discarded_copy_released(&mut self) -> Result<bool, ProbeError> {
        match &mut self.converter {
            Some(converter) => converter.release_discarded_copy(),
            None => Ok(true),
        }
    }

    /// Drop the conversion in progress, counted.
    fn discard_conversion(&mut self, counters: &mut CaptureCounters) {
        if self.pending.take().is_some() {
            counters.video_discarded = counters.video_discarded.saturating_add(1);
        }
    }

    /// Drop the video work in progress at a pause or a topology change; each
    /// dropped frame is counted.
    fn discard(&mut self, counters: &mut CaptureCounters) {
        self.discard_conversion(counters);
    }

    /// Release the pending conversion before draining stills at the boundary.
    fn end_loop(&mut self) {
        self.pending = None;
    }
}

/// Delivery must account for suspend before checking an old
/// deadline before accounting for suspend. Repeated wakes never renew it.
fn conversion_expired(deadline: Option<&mut Instant>, watch: &mut SuspendWatch,
    marks: SuspendMarks, now: Instant,
) -> bool {
    let slept = watch.slept(marks);
    let Some(deadline) = deadline else { return false };
    if slept { *deadline = now + CONVERSION_DEADLINE; }
    now >= *deadline
}

/// Submit one approved frame for video conversion. A busy or failed
/// conversion is counted as pressure on the frame's slot.
fn convert(
    target: &VideoTarget, converter: &mut gpu::Converter, pending: &mut Option<PendingConversion>,
    owned: &Texture, metadata: &FrameMetadata,
    size: SizeInt32, now: Instant, counters: &mut CaptureCounters, busy: &mut RunLog,
) -> Result<(), ProbeError> {
    if pending.is_none()
        && let Some(sample) = converter.submit(owned, size.Width, size.Height)?
    {
        *pending = Some(PendingConversion { sample, metadata: metadata.clone(), deadline: now + CONVERSION_DEADLINE });
    } else {
        #[cfg(feature = "dev-log")]
        {
            use super::video_diagnostics::Stage;
            let (reason, detail) = if let Some(pending) = pending.as_ref() {
                // Keep the pre-probe timing: this measures how long the owner
                // went without checking, rather than reporting zero after it.
                let detail = pending.sample.timing.detail();
                let (reason, stage) = match converter.ready(&pending.sample) {
                    Ok(true) => ("ready_uncollected", Stage::BusyReadyUncollected),
                    Ok(false) => ("gpu_pending", Stage::BusyGpuPending),
                    Err(_) => ("probe_error", Stage::BusyProbeError),
                };
                converter.diagnostics.record(stage, Duration::ZERO);
                (reason, detail)
            } else {
                converter.diagnostics.record(Stage::NoOutputResource, Duration::ZERO);
                ("no_output_resource", String::new())
            };
            busy.note(|| format!("reason={reason} {detail} iteration_age_us={}", now.elapsed().as_micros()));
            converter.diagnostics.maybe_flush();
        }
        #[cfg(not(feature = "dev-log"))]
        let _ = busy;
        counters.video_pressure = counters.video_pressure.saturating_add(1);
        slots::CaptureMark::Conversion.send(&target.evidence, metadata.admission, metadata.source_t_us, counters);
    }
    Ok(())
}

/// An HDR monitor without an SDR white level is captured through the system
/// BGRA8 conversion; the condition is a health row (VID-8).
fn report_conversion(worker: &WorkerSession, monitor: MonitorId, color: CaptureColor, white: Option<std::num::NonZeroU32>,
    prefix: Option<&mut super::pipeline::InputPrefix>) {
    if color == CaptureColor::HdrSystemBgra8 && white.is_none() {
        worker.report_health(HealthKind::HdrWhiteLevelUnavailable,
            Failure::new(FailureComponent::Capture, "Read the HDR display SDR white level", None), Some(monitor), true, prefix);
    }
}

fn next_geometry(old: GeometryEpoch) -> Result<GeometryEpoch, ProbeError> {
    Ok(GeometryEpoch(old.0.checked_add(1).ok_or_else(|| unavailable("The monitor geometry epoch overflowed"))?))
}

fn next_capture(old: CaptureEpoch) -> Result<CaptureEpoch, ProbeError> {
    Ok(CaptureEpoch(old.0.checked_add(1).ok_or_else(|| unavailable("The monitor capture epoch overflowed"))?))
}

fn same_format(old: &Output, new: &Output) -> bool {
    old.same_item(new) && old.rotation == new.rotation
        && old.hdr == new.hdr && old.sdr_white == new.sdr_white && old.bounds.size() == new.bounds.size()
}

fn metadata(
    display: &display::Monitor, selected: &SelectedMonitor, geometry_epoch: GeometryEpoch,
    capture_epoch: CaptureEpoch, capture: &wgc::Capture, color: CaptureColor,
    fp16_fallback_hresult: Option<i32>, video_connected: bool,
) -> MonitorCapture {
    MonitorCapture {
        device_path: display.key.as_str().to_owned(),
        geometry: display.geometry(selected.id, geometry_epoch),
        capture_epoch,
        refresh_numerator: display.refresh.map(|refresh| refresh.0),
        refresh_denominator: display.refresh.map(|refresh| refresh.1),
        rotation: display.rotation,
        primary: display.primary,
        hdr: display.hdr,
        sdr_white_level: display.sdr_white,
        conversion: color,
        tone_map: (color == CaptureColor::HdrToneMappedToSdr).then(|| hdr::TONE_MAP.to_owned()),
        fp16_fallback_hresult,
        border_visible: capture.border_visible,
        cursor_in_pixels: false,
        video_connected,
        counters: CaptureCounters::default(),
        unavailable: display.unavailable.clone(),
    }
}

#[cfg(test)]
#[path = "monitor/scheduling_tests.rs"]
mod scheduling_tests;

#[cfg(test)]
#[path = "monitor/integration_tests.rs"]
pub(super) mod integration_tests;
