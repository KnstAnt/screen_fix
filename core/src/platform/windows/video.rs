//! Each monitor owns its encoder. PNG closes the writer and Frames publishes the result.

mod frames;
#[cfg(all(test, feature = "dev-log"))]
#[path = "video/selection_comparison.rs"]
mod selection_comparison;
#[cfg(test)]
pub(super) use frames::publish_fixture_rotation;
mod segment;

use std::sync::Arc;
use std::{
    collections::{BTreeMap, VecDeque},
    ops::ControlFlow,
    sync::mpsc::{self, SyncSender},
    time::{Duration, Instant},
};

use windows::Win32::Media::MediaFoundation::*;

use crate::{
    devlog::devlog,
    capture::frame::FrameMetadata,
    config::SelectedMonitor,
    package::{
        ArtifactKind,
        diagnostics::{Failure, FailureComponent},
        metadata::{AttemptLayout, CaptureCounters, Geometry, MonitorCapture, MonitorVideo, RejectedEncoder, SegmentEncoding, VideoCapacity, VideoCounters},
        outcome::HealthKind,
    },
    protocol::{AdmissionEpoch, ClockOrigin, MonitorId, SegmentId, SessionTimeUs},
    platform::windows::controller::{PausedVideo, SuspendWatch, WorkerSession},
    session::{AdmissionBoundary, fault::FaultReport},
};

#[cfg(test)]
use super::context::FramePolicy;
use super::{context::ELEVATED_FRAME_WAIT_US, ProbeError, ProbeKind, RecordingReport, capture_device, clock, display, encode, encoder, gpu, h264, io_error, monitor, mp4, slots, stage, unavailable};

pub(super) use frames::{Frames, FramesAdmission, JournalCommand};
use frames::{Lane, Mark};
use segment::{Closed, Segment, Verifying};

type FinishMessage = (super::still_png::FinishResult, Option<channel::Sender<RecordingReport>>,
    channel::Sender<encoder::Probe>);

/// One reply per closed part. Dropping an unserviced job closes only its reply.
pub(super) struct FinishReply {
    destination: channel::Sender<FinishMessage>,
    reports: Option<channel::Sender<RecordingReport>>,
    probes: channel::Sender<encoder::Probe>,
}

impl FinishReply {
    pub(super) fn deliver(self, result: super::still_png::FinishResult) {
        self.destination.send((result, self.reports, self.probes));
    }
}

const ROTATION_US: i64 = 60_000_000;
const IDR_ALLOWANCE_US: i64 = 1_000_000;
const US_PER_SECOND: u64 = 1_000_000;
/// Picture slack beyond the segment span, kept from the previous fixed bound.
const SEGMENT_PICTURE_MARGIN: u64 = 2;
/// Staged-slot slack beyond one segment, kept from the previous fixed bound.
const STAGED_SLOT_MARGIN: u64 = 4;
/// Existing Frames stall allowance, retained for the row-21 watchdog.
const VERIFICATION_ALLOWANCE_US: u64 = (ROTATION_US + IDR_ALLOWANCE_US).unsigned_abs();

/// Bounds for one encoder format. A segment spans at most the rotation
/// period plus the IDR allowance at the effective frame rate.
pub(super) fn capacity_for(fps: u32) -> VideoCapacity {
    let span_us = ROTATION_US.unsigned_abs().saturating_add(IDR_ALLOWANCE_US.unsigned_abs());
    let segment_pictures = span_us.saturating_mul(u64::from(fps)).div_ceil(US_PER_SECOND)
        .saturating_add(SEGMENT_PICTURE_MARGIN);
    // Preserve the established two-segment staging capacity.
    VideoCapacity { segment_pictures, staged_slots: segment_pictures.saturating_add(STAGED_SLOT_MARGIN).saturating_mul(2) }
}

/// Frames the slot selection holds: the previous slot's frame, the
/// undecided slot's candidate and a later slot's watermark frame.
pub(super) const SELECTION_FRAMES: usize = 3;
use super::pipeline::channel;

#[derive(Clone)]
pub(super) struct Observation {
    pub withdrawn: bool,
    pub input: encode::Input,
    pub metadata: FrameMetadata,
    pub available: SessionTimeUs,
    pub change: Option<f64>,
}

/// The worker's frames staging overflowed after a one-slot wait (§6.2 row 20).
const STAGING_OVERFLOW: &str = "The video frames staging exceeded its bound";

pub(super) struct Finished {
    pub video: MonitorVideo,
    pub capture: CaptureCounters,
    pub epochs: Vec<MonitorCapture>,
    pub outcome: Result<Option<AdmissionBoundary>, ProbeError>,
    pub required_finalization_failure: Option<&'static str>,
}

struct CaptureGeometry {
    updates: channel::Receiver<Option<crate::capture::frame::MonitorGeometry>>,
    current: Option<crate::capture::frame::MonitorGeometry>,
}

impl CaptureGeometry {
    fn latest(&mut self) -> Option<crate::capture::frame::MonitorGeometry> {
        if let Ok(update) = self.updates.try_recv() { self.current = update; }
        self.current
    }
}

pub(super) fn run(
    monitor: &SelectedMonitor, worker: &WorkerSession, layout: &AttemptLayout,
    frames: &Frames, policy: super::context::MediaPolicy, capture_policy: super::context::MediaPolicy, capture_setup: SyncSender<monitor::Setup>, ready: SyncSender<monitor::Ready>,
    reports: Option<channel::Sender<RecordingReport>>,
    png: super::still_png::Inbox, finish: super::mp4::handoff::Sender, still_rows: super::still_rows::Rows,
    history: &mut crate::package::metadata::EncoderNegotiation,
) -> Result<Finished, ProbeError> {
    #[cfg(feature = "dev-log")]
    let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
    let lane = frames.lane(monitor.id)?;
    let exit = ExitMark(&lane.mark);
    let finish = finish.bind()?;
    let display = display::resolve(&monitor.key)?;
    let luid = stage(unsafe { display.adapter.GetDesc1() }, "Read the display adapter")?.AdapterLuid;
    let device = capture_device(&display.adapter)?;
    let geometry = geometry_for(&display, monitor)?;
    let source = [geometry.source_size[0] as u32, geometry.source_size[1] as u32];
    let requested_fps = worker.config().profile().capture_pace().frames_per_second();
    // The capture owner starts after selection, so the startup self-check
    // pictures are converted here, while this thread alone holds the device.
    let encoder = encoder::select(&display.adapter, luid, source, requested_fps,
        &mut |encoding| encoder::probe_input(&device, encoding),
        &mut |attempt| worker.report_encoder_attempt(history, monitor.id, attempt))
        .map_err(|failure| {
            report_rejected(worker, monitor.id, &failure.rejected, None);
            failure.last
        })?;
    let geometry = video_geometry(geometry, encoder.format);
    let mut summary = empty_summary(monitor.id, encoder.format.fps, encoder.software());
    let wake = worker.pipeline_notify().video_wake(monitor.id)
        .ok_or_else(|| unavailable("The selected video monitor has no pipeline endpoint"))?;
    wake.bind();
    let withdrawals = worker.pipeline_notify().connect_video_withdrawals(monitor.id)
        .ok_or_else(|| unavailable("The video withdrawal endpoint could not be connected"))?;
    let prefix = worker.pipeline_notify().connect_video_prefix(monitor.id)
        .ok_or_else(|| unavailable("Connect the video admission input"))?;
    let (send, receive) = channel::channel(wake.clone());
    let (geometry_updates, updates) = channel::channel_with_capacity(wake.clone(), 1);
    let (reconfigure, changes) = channel::channel(wake.clone());
    let (probe, probes) = channel::channel(worker.pipeline_notify().capture_wake()
        .ok_or_else(|| unavailable("The capture owner has no pipeline endpoint"))?);
    // Every format this monitor can later activate, hardware or software,
    // is bounded by the highest qualifiable frame rate.
    let evidence = slots::Evidence::new(capacity_for(encoder::max_effective_fps(requested_fps)).staged_slots);
    let (mark_send, mark_receive) = channel::channel_with_capacity(wake.clone(), evidence.slots() as usize);
    let video_input = monitor::VideoTarget {
        send, geometry_updates, device, adapter: luid.into(), source_bounds: display.bounds, encoding: encoder.encoding(),
        rejected: encoder.rejected.len(), evidence: mark_send, reconfigure, probes,
    };
    let loss = VideoLoss { worker, id: monitor.id, probes: &probe, reports: reports.as_ref() };
    let (finished, capture) = mpsc::sync_channel(1);
    capture_setup.send(monitor::Setup { media: capture_policy, selected: monitor.clone(), video: video_input, png, rows: still_rows, ready, finished })
        .map_err(|_| unavailable("The capture thread stopped during setup"))?;
    drop(capture_setup);
    let recording = record(monitor, layout, frames, lane, policy, CaptureGeometry { updates, current: None }, &wake, receive, changes, withdrawals, prefix,
        slots::CaptureMarks { receive: mark_receive, future: None }, encoder, geometry, &mut summary, loss, &evidence, probe.clone(), &finish, history);
    // No further row of this worker can follow (§6.5 closing).
    drop(exit);
    if let Err(error) = &recording {
        worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Video)));
    }
    let capture = capture.recv().map_err(|_| unavailable("The monitor capture owner terminated unexpectedly"))?;
    let mut required_finalization_failure = None;
    let outcome = recording.and_then(|closing| {
        required_finalization_failure = closing.required_finalization_failure;
        let cutoff = capture.outcome?;
        if closing.cutoff != cutoff {
            return Err(unavailable("Capture and video closed at different boundaries"));
        }
        Ok(cutoff)
    });
    Ok(Finished { video: summary, capture: capture.counters, epochs: capture.epochs, outcome,
        required_finalization_failure })
}

/// A worker that leaves `run` early, before or after recording, constrains
/// the frames merge no longer.
struct ExitMark<'a>(&'a Mark);

impl Drop for ExitMark<'_> {
    fn drop(&mut self) { self.0.exit(); }
}

impl Lane {
    fn send_packet(&self, packet: frames::Packet) -> Result<(), ProbeError> {
        // Eviction follows the normal FIFO policy. A closed merge cannot accept any later row.
        match self.rows.send_counted(packet, |_| ()) {
            channel::Delivery::Queued | channel::Delivery::Evicted(()) => Ok(()),
            channel::Delivery::Closed => Err(unavailable("The frames merge owner closed the video lane")
                .with_kind(ProbeKind::FramesLaneClosed)),
        }
    }
}

/// Failures of the frames stream end the attempt (§6.2 rows 1 and 20);
/// every other video failure loses this monitor's video only.
fn fails_attempt(error: &ProbeError) -> bool {
    error.journal.is_some() || matches!(error.kind(), ProbeKind::FramesLaneClosed | ProbeKind::StagingOverflow)
}

fn geometry_for(display: &display::Monitor, monitor: &SelectedMonitor) -> Result<Geometry, ProbeError> {
    let (left, top, right, bottom) = display.bounds.edges();
    let size = display.size()?;
    Ok(Geometry { display_id: monitor.key.as_str().into(), desktop_rect: [left, top, right, bottom],
        source_size: [size.Width, size.Height], video_size: [0, 0], content_rect: None, video_scale: None })
}

fn video_geometry(mut geometry: Geometry, format: gpu::VideoFormat) -> Geometry {
    geometry.video_size = format.encoded;
    geometry.content_rect = Some([0, 0, format.content[0], format.content[1]]);
    geometry.video_scale = Some(f64::from(format.content[0].max(format.content[1]))
        / f64::from(format.source[0].max(format.source[1])));
    geometry
}

struct RecordedSlot {
    slot: u64,
    pts: i64,
    duration: i64,
    forced: bool,
}

struct Selection<'a> {
    receive: &'a mut channel::Receiver<Observation>,
    wake: &'a Arc<channel::Wake>,
    /// First frame of a later slot or admission.
    future: Option<Observation>,
    /// The newest eligible frame of the undecided slot.
    candidate: Option<Observation>,
    previous: Option<Observation>,
    missing: bool,
}

impl Selection<'_> {
    // A nonempty transport can contain only later slots. Wait for a new
    // notification on the common monitor wake, regardless of FIFO depth.
    fn wait(&self, deadline: Option<Instant>) {
        if !self.wake.take() { self.wake.wait(deadline); }
    }

    fn next(&mut self, active: &super::live_repair::Withdrawals) -> Option<Observation> {
        if let Some(head) = self.future.take() { return Some(head); }
        match self.receive.try_recv() {
            Ok(mut frame) => {
                frame.withdrawn |= active.contains(frame.metadata.id);
                Some(frame)
            }
            Err(concurrent_queue::PopError::Empty) => None,
            Err(concurrent_queue::PopError::Closed) => { self.missing = true; None }
        }
    }

    fn before_format_change(&mut self, epoch: AdmissionEpoch) -> Option<Observation> {
        self.future.take().filter(|frame| frame.metadata.admission > epoch)
    }

    // Retire the closed prefix only. The first Resume frame stays ahead of
    // every remaining message and still receives individual withdrawals.
    fn retain_later(&mut self, closed: AdmissionEpoch, other_epoch: &mut u64,
        active: &super::live_repair::Withdrawals) {
        for _ in 0..channel::CAPACITY + usize::from(self.future.is_some()) {
            let Some(frame) = self.next(active) else { break };
            if frame.metadata.admission > closed {
                self.future = Some(frame);
                break;
            }
            *other_epoch = other_epoch.saturating_add(1);
        }
    }

    /// Take the received frames of the slot `[start, end)` until the first
    /// frame of a later slot. Frames arrive in source order, so that frame is
    /// the watermark after which the slot can receive nothing (D-10 A).
    /// Frames not selected are counted by cause.
    fn collect(
        &mut self, epoch: AdmissionEpoch, start: SessionTimeUs, end: SessionTimeUs,
        available_before: SessionTimeUs, active: &super::live_repair::Withdrawals,
        accepts: impl Fn(&Observation) -> bool, counters: &mut VideoCounters,
    ) {
        let count = |counter: &mut u64| *counter = counter.saturating_add(1);
        // A stop or pause can shorten a slot while its decision is pending.
        if self.candidate.as_ref().is_some_and(|frame|
            frame.metadata.source_t_us >= end || frame.available >= available_before) {
            self.candidate = None;
            count(&mut counters.frames_rejected);
        }
        for _ in 0..channel::CAPACITY + usize::from(self.future.is_some()) {
            let Some(frame) = self.next(active) else { break };
            let source = frame.metadata.source_t_us;
            if frame.metadata.admission > epoch || (frame.metadata.admission == epoch && source >= end) {
                self.future = Some(frame);
                break;
            }
            if frame.metadata.admission != epoch {
                count(&mut counters.frames_other_epoch);
            } else if source < start {
                count(&mut counters.arrived_after_decision);
            } else if frame.available < available_before && accepts(&frame) {
                if self.candidate.is_some() { count(&mut counters.frames_superseded); }
                if self.candidate.as_ref().is_none_or(|old| source >= old.metadata.source_t_us) {
                    self.candidate = Some(frame);
                }
                continue;
            } else {
                count(&mut counters.frames_rejected);
            }
        }
    }
}

pub(super) struct Withdrawal { pub id: crate::protocol::FrameId, pub captured: SessionTimeUs }

struct VideoWithdrawals {
    receive: channel::Receiver<Withdrawal>,
    active: super::live_repair::Withdrawals,
    cleanup_at: Instant,
}
impl VideoWithdrawals {
    fn new(receive: channel::Receiver<Withdrawal>) -> Self {
        Self { receive, active: Default::default(), cleanup_at: Instant::now() + super::live_repair::CLEANUP_INTERVAL }
    }
}

// Selection::next applies earlier individual withdrawals. receive_withdrawals
// marks every held source in place, including the watermark and repeats.
fn source_permission(policy: &super::context::BanSnapshot,
    frame: &FrameMetadata) -> std::io::Result<bool> {
    crate::platform::windows::trace_result!(VideoPermission, [frame.id.monitor.0 as u64, frame.id.epoch.0 as u64, frame.id.sequence.0], {
        let bounds = super::repair::capture_bounds(frame.source_t_us, frame.source_uncertainty_us)?;
        Ok(!policy.prohibited(frame.admission, bounds))
    })
}

#[cfg(test)]
pub(super) fn fixture_source_permission(policy: &FramePolicy, frame: &FrameMetadata) -> std::io::Result<Option<bool>> {
    source_permission(&policy.fixture_bans(), frame).map(Some)
}

/// The video owner retains unresolved encoder rows across format and epoch boundaries.
#[derive(Default)]
struct Publication {
    /// The first slot not yet in the frames lane.
    published_through: u64,
    /// Rows still dependent on an earlier unresolved encoder output.
    staged: BTreeMap<u64, slots::Row>,
    /// The staged row bound: this format's, or a larger earlier one while
    /// rows staged under it remain.
    staging_bound: u64,
    /// The frames receipt of the latest decided row (§6.5).
    last_receipt: Option<SessionTimeUs>,
    /// Paused slot ranges that the publication prefix skips.
    paused_slots: VecDeque<(u64, u64)>,

}

impl Publication {
    /// A format change within an epoch only updates the staging capacity.
    fn begin_epoch(&mut self, next: u64, opening: AdmissionBoundary, mark: &Mark) {
        if self.staged.is_empty() {
            self.published_through = next;
            self.paused_slots.clear();
        }
        self.publish_mark(opening, mark);
    }

    fn floor(&self, opening: AdmissionBoundary) -> SessionTimeUs {
        self.last_receipt.map_or(opening.time, |last| last.max(opening.time))
    }

    /// The first unresolved row bounds future packets. Without one the
    /// next receipt follows the last row and the current epoch's opening.
    fn publish_mark(&self, opening: AdmissionBoundary, mark: &Mark) {
        let receipt = self.staged.values().next().map_or_else(|| self.floor(opening), |row| row.receipt);
        mark.publish(opening.epoch, receipt, self.published_through);
    }
}

pub(super) fn next_capture_segment(last: u32) -> Option<SegmentId> {
    last.checked_add(1).map(|next| SegmentId(next | 1))
}

/// A pause may separate a failed stream from its replacement or first IDR.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Recovery {
    #[default]
    Normal,
    Reactivate,
    Software,
    AwaitIdr,
}

/// The worker's slot and segment progress across epochs.
#[derive(Default)]
struct Progress {
    /// The next slot to decide.
    next: u64,
    recovery: Recovery,
    /// The number of the last opened segment.
    segment_number: u32,
    required_finalization_failure: Option<&'static str>,
}

/// The parties told when this monitor's video is lost (L-required, §6.2 row 9).
#[derive(Clone, Copy)]
struct VideoLoss<'a> {
    worker: &'a WorkerSession,
    id: MonitorId,
    probes: &'a channel::Sender<encoder::Probe>,
    reports: Option<&'a channel::Sender<RecordingReport>>,
}

impl VideoLoss<'_> {
    /// This monitor's video can no longer be produced.
    fn lose(&self, summary: &mut MonitorVideo, error: &ProbeError, prefix: &mut super::pipeline::InputPrefix) {
        if summary.unavailable { return; }
        summary.unavailable = true;
        // A terminal loss also ends encoder probe requests for this monitor.
        self.probes.close();
        let code = error.source.as_ref().map(|source| source.code().0);
        devlog!("video", "lost m{} stage={:?} kind={:?} error={:?} hresult={}", self.id.0, error.stage, error.kind, error.to_string(),
            crate::devlog::native_code(code));
        let failure = self.worker.video_failed(self.id, Failure::new(FailureComponent::Video, error.stage, code), prefix);
        RecordingReport::Video(failure).submit(self.worker, self.reports);
    }

    /// Release an encoder. A failed release loses this monitor's video only.
    fn release(&self, encoder: encoder::Encoder, summary: &mut MonitorVideo, prefix: &mut super::pipeline::InputPrefix) {
        if let Err(error) = encoder.finish() {
            self.lose(summary, &error, prefix);
        }
    }
}

struct Video<'a> {
    #[cfg(test)]
    fixture_now: Option<SessionTimeUs>,
    #[cfg(test)]
    fixture_replay: Option<(u64, u64)>,
    #[cfg(test)]
    fixture_software: Option<channel::Sender<Observation>>,
    power: &'a mut super::controller::MonitorPower,
    input_prefix: &'a mut super::pipeline::InputPrefix,
    finish: &'a super::mp4::handoff::VideoPort,
    id: MonitorId,
    worker: &'a WorkerSession,
    layout: &'a AttemptLayout,
    frames: &'a Frames,
    lane: &'a Lane,
    policy: &'a mut super::context::MediaPolicy,
    capture_geometry: &'a mut CaptureGeometry,
    changes: &'a mut channel::Receiver<monitor::FormatRequest>,
    change: Option<monitor::FormatRequest>,
    change_ready: bool,
    marks: &'a mut slots::CaptureMarks,
    evidence: &'a slots::Evidence,
    loss: VideoLoss<'a>,
    timeline: slots::Timeline,
    opening: AdmissionBoundary,
    cutoff: Option<AdmissionBoundary>,
    selection: Selection<'a>,
    outstanding: VecDeque<RecordedSlot>,
    headers: h264::Headers,
    current: Option<Segment>,
    force_pending: bool,
    summary: &'a mut MonitorVideo,
    publication: &'a mut Publication,
    progress: &'a mut Progress,
    clock: ClockOrigin,
    preserve_rotation_part: bool,
    approval_break: bool,
    withdrawals: &'a mut VideoWithdrawals,
    elevated: bool,
    geometry: Geometry,
    encoding: Option<gpu::Encoding>,
    /// Hardware candidates rejected when the active format was selected.
    rejected_encoders: Vec<RejectedEncoder>,
    /// Derived from the timeline's effective fps.
    capacity: VideoCapacity,
    /// The suspends seen by the encoder loop.
    suspends: SuspendWatch,
}

struct Closing {
    cutoff: Option<AdmissionBoundary>,
    required_finalization_failure: Option<&'static str>,
}

/// The decision point of one slot: when it is decided, its end limited by
/// the cutoff, and the cutoff once admission closed.
#[derive(Clone, Copy)]
struct SlotDecision {
    slot: slots::Slot,
    at: SessionTimeUs,
    end: SessionTimeUs,
    cutoff: Option<SessionTimeUs>,
}

/// Why an open segment is finished, for the development log.
#[derive(Clone, Copy)]
enum SegmentEnd {
    /// An IDR started the next segment.
    Rotation,
    /// An approval-suppressed slot gap broke the segment.
    ApprovalGap,
    /// The encoder loop ended: see `Video::end_reason`.
    EncoderEnd,
}

/// The admission of the worker's current epoch.
enum EpochAdmission {
    /// The epoch records; the session time now.
    Open(SessionTimeUs),
    /// The epoch closed at this boundary.
    Closed(AdmissionBoundary),
}

/// One health row per hardware encoder candidate rejected by a selection (V4).
fn report_rejected(worker: &WorkerSession, id: MonitorId, rejected: &[RejectedEncoder],
    mut prefix: Option<&mut super::pipeline::InputPrefix>) {
    for rejected in rejected {
        let cause = match &rejected.cause {
            std::borrow::Cow::Borrowed(cause) => *cause,
            std::borrow::Cow::Owned(_) => "Qualify a hardware H.264 encoder",
        };
        worker.report_health(HealthKind::EncoderCandidateRejected,
            Failure::new(FailureComponent::Video, cause, rejected.native_code), Some(id), false, prefix.as_deref_mut());
    }
}

const ROTATION_IDR_MISSING: &str = "The H.264 encoder did not produce a verified rotation IDR within one second";
/// A segment interrupted during IDR rotation was not published by Stop.
const ROTATION_PART_UNPUBLISHED: &str = "Publish the segment interrupted during IDR rotation";
const ADMISSION_UNCLOSED: &str = "Video admission changed without closing its slot prefix";
/// One self-check picture converted by the capture owner (VID-12). An
/// admission change while waiting supersedes the format request.
fn capture_probe(
    worker: &WorkerSession, monitor: MonitorId, probe: &channel::Sender<encoder::Probe>, prefix: &mut super::pipeline::InputPrefix, opening: AdmissionBoundary, encoding: gpu::Encoding, recovery: bool,
) -> Result<encode::Input, ProbeError> {
    let wake = worker.pipeline_notify().video_wake(monitor).ok_or_else(encoder::interruption)?;
    let (reply, mut result) = channel::channel_with_capacity(wake, 1);
    if matches!(probe.send_counted(encoder::Probe::Picture { encoding, reply, recovery }, |_| ()), channel::Delivery::Closed) {
        return Err(encoder::interruption());
    }
    loop {
        match result.try_recv() {
            Ok(input) => return input,
            Err(error) if error.is_closed() => return Err(encoder::interruption()),
            Err(_) => {}
        }
        if prefix.epoch_cutoff(opening, ADMISSION_UNCLOSED)?.is_some() {
            return Err(encoder::interruption());
        }
        result.wait(None);
    }
}

fn record(
    monitor: &SelectedMonitor, layout: &AttemptLayout, frames: &Frames, lane: &Lane,
    mut policy: super::context::MediaPolicy, mut capture_geometry: CaptureGeometry, wake: &Arc<channel::Wake>,
    mut receive: channel::Receiver<Observation>, mut changes: channel::Receiver<monitor::FormatRequest>, withdrawals: channel::Receiver<Withdrawal>,
    mut prefix: super::pipeline::InputPrefix, mut marks: slots::CaptureMarks, encoder: encoder::Encoder, mut geometry: Geometry,
    summary: &mut MonitorVideo, loss: VideoLoss<'_>, evidence: &slots::Evidence,
    probe: channel::Sender<encoder::Probe>, finish: &super::mp4::handoff::VideoPort,
    history: &mut crate::package::metadata::EncoderNegotiation,
) -> Result<Closing, ProbeError> {
    let worker = loss.worker;
    let Some(mut start) = prefix.wait_for_start()? else {
        encoder.finish()?;
        return Ok(Closing { cutoff: None, required_finalization_failure: None });
    };
    let id = monitor.id;
    let mut fps = encoder.format.fps;
    let mut encoder = Some(encoder);
    let mut origin = start.boundary.time;
    let mut progress = Progress::default();
    let mut publication = Publication::default();
    let mut withdrawals = VideoWithdrawals::new(withdrawals);
    let mut power = worker.power().monitor(id, true).ok_or_else(|| unavailable("Connect video suspend events"))?;
    let mut future = None;
    publication.begin_epoch(progress.next, start.boundary, &lane.mark);
    loop {
        let capacity = capacity_for(fps);
        // The slot evidence is sized for the highest qualifiable frame rate.
        if capacity.staged_slots > evidence.slots() {
            return Err(unavailable("The video format exceeds the monitor's slot evidence bound"));
        }
        publication.staging_bound = if publication.staged.is_empty() { capacity.staged_slots }
            else { publication.staging_bound.max(capacity.staged_slots) };
        let timeline = slots::Timeline::new(origin, fps)?.with_first(progress.next);
        let initial = power.receive();
        let mut state = Video {
            #[cfg(test)] fixture_now: None, #[cfg(test)] fixture_replay: None, #[cfg(test)] fixture_software: None,
            power: &mut power, input_prefix: &mut prefix, finish, id, worker, layout, frames, lane, policy: &mut policy, capture_geometry: &mut capture_geometry, changes: &mut changes, change: None, change_ready: false,
            marks: &mut marks, evidence, loss, timeline,
            opening: start.boundary, cutoff: None,
            selection: Selection {
                receive: &mut receive, wake, future: future.take(), candidate: None, previous: None, missing: false,
            },
            suspends: SuspendWatch::new(initial),
            outstanding: VecDeque::with_capacity(4), headers: h264::Headers::default(), current: None,
            force_pending: false, summary: &mut *summary, geometry: geometry.clone(),
            publication: &mut publication, progress: &mut progress, clock: start.clock,
            preserve_rotation_part: false,
            approval_break: false,
            withdrawals: &mut withdrawals, elevated: start.elevated,
            encoding: encoder.as_ref().map(encoder::Encoder::encoding),
            rejected_encoders: encoder.as_ref().map(|encoder| encoder.rejected.clone()).unwrap_or_default(),
            capacity,
        };
        state.publish_resolved()?;
        state.run_encoder(&mut encoder, history)?;
        fps = state.summary.fps;
        let known_boundary = if let Some(cut) = state.cutoff
            && !state.change_ready && state.progress.next >= state.timeline.closed_prefix(cut.time)? {
            let boundary = PausedVideo { monitor: id, first_paused_slot: state.progress.next, fps };
            worker.video_boundary(cut, boundary);
            Some((cut, boundary))
        } else { None };
        let missing = if state.summary.unavailable { slots::Missing::EncoderUnavailable } else { slots::Missing::EncoderSkipped };
        state.close_open_segment(missing)?;
        if state.summary.unavailable && let Some(active) = encoder.take() {
            loss.release(active, state.summary, state.input_prefix);
        }
        if encoder.is_none() && !state.change_ready {
            let reason = if state.summary.unavailable { slots::Missing::EncoderUnavailable } else { slots::Missing::MonitorMissing };
            state.complete_unavailable(reason)?;
        }
        let cutoff = state.cutoff;
        let transition = if state.change_ready {
            state.change.take()
        } else {
            if let Some(change) = state.change.take() {
                if change.reply.try_send(monitor::FormatReply::ChangedAgain).is_ok() {
                    worker.pipeline_notify().publish(super::pipeline::Event::Video);
                }
            }
            None
        };
        let feedback = transition.as_ref().map(|_| state.timeline.slot(state.progress.next)).transpose()?;
        if let Some((change, boundary)) = transition.zip(feedback) {
            // The old format ends here. A later admission belongs to Resume.
            future = state.selection.before_format_change(state.opening.epoch);
            drop(state);
            origin = boundary.start;
            let mut target = FormatOwner { history, prefix: &mut prefix, monitor, opening: start.boundary, probe: &probe, loss };
            let next_geometry = target.change_format(change, &mut encoder, summary)?;
            if encoder.is_none() || next_geometry.is_some() { progress.recovery = Recovery::Normal; }
            if let Some(next_geometry) = next_geometry {
                geometry = next_geometry;
                fps = summary.fps;
            }
            continue;
        }
        let Some(closed) = cutoff else { return Err(unavailable("The video owner did not receive its closing boundary")) };
        let boundary = match known_boundary {
            Some((cut, boundary)) if cut == closed => boundary,
            _ => {
                let boundary = PausedVideo { monitor: id, first_paused_slot: state.progress.next, fps };
                worker.video_boundary(closed, boundary);
                boundary
            }
        };
        // Every decided row of the closed epoch is in the lane, or the mark
        // keeps constraining at the first that is not (§6.5 closing).
        state.publish_resolved()?;
        if state.publication.staged.is_empty() {
            lane.mark.close(closed);
        }
        // A Resume delivered together with the close uses the same retained head.
        let mut pending = !state.publication.staged.is_empty();
        let reopened = loop {
            state.selection.retain_later(closed.epoch, &mut state.summary.counters.frames_other_epoch,
                &state.withdrawals.active);
            state.receive_withdrawals()?;
            if let Some(reopened) = state.input_prefix.try_reopen(closed, state.clock)? { break reopened; }
            if pending { pending = state.publish_paused(closed)?; }
            state.selection.wait(Some(state.withdrawals.cleanup_at));
        };
        let Some(opened) = reopened else {
            state.drain_lane()?;
            let complete = state.publication.published_through == state.progress.next && state.publication.staged.is_empty();
            state.summary.close_interval();
            drop(state);
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("fifo", "video_monitor={id:?} observations={:?} geometry={:?} formats={:?} marks={:?} withdrawals={:?} probe={:?}",
                receive.counts(), capture_geometry.updates.counts(), changes.counts(), marks.receive.counts(), withdrawals.receive.counts(), probe.counts());
            if !complete {
                return Err(unavailable("The video slot journal does not cover the complete admitted prefix"));
            }
            if let Some(active) = encoder.take() {
                loss.release(active, summary, &mut prefix);
            }
            return Ok(Closing { cutoff, required_finalization_failure: progress.required_finalization_failure });
        };
        state.marks.apply(state.opening.epoch, state.timeline, state.evidence)?;
        state.freeze_late();
        future = state.selection.future.take();
        if state.encoding.is_some_and(|mode| mode.software) {
            geometry = state.geometry.clone();
        }
        drop(state);
        if summary.unavailable && let Some(active) = encoder.take() {
            loss.release(active, summary, &mut prefix);
        }
        progress.next = boundary.end_exclusive(closed.time, opened.boundary.time)
            .ok_or_else(|| unavailable("The paused video slot range overflowed"))?;
        publication.paused_slots.push_back((boundary.first_paused_slot, progress.next));
        start = opened;
        origin = start.boundary.time;
        publication.begin_epoch(progress.next, start.boundary, &lane.mark);
    }
}

/// The parties of a format change (VID-9): the video owner of one monitor
/// and the capture owner that requested it.
struct FormatOwner<'a> {
    history: &'a mut crate::package::metadata::EncoderNegotiation,
    prefix: &'a mut super::pipeline::InputPrefix,
    monitor: &'a SelectedMonitor,
    opening: AdmissionBoundary,
    probe: &'a channel::Sender<encoder::Probe>,
    loss: VideoLoss<'a>,
}

impl FormatOwner<'_> {
    /// Apply a format change at its boundary slot: release the old encoder,
    /// select one for the new output and reply to the capture owner. Returns
    /// the new video geometry once an encoder is active; `summary.fps` then
    /// holds its frame rate.
    fn change_format(
        &mut self, change: monitor::FormatRequest, encoder: &mut Option<encoder::Encoder>, summary: &mut MonitorVideo,
    ) -> Result<Option<Geometry>, ProbeError> {
        let monitor::FormatRequest { output, device, reply, .. } = change;
        let (decided, geometry) = self.decide(output, device, encoder, summary)?;
        if reply.try_send(decided).is_ok() {
            self.loss.worker.pipeline_notify().publish(super::pipeline::Event::Video);
        }
        Ok(geometry)
    }

    /// The reply to a format request, and the new video geometry once an
    /// encoder is active.
    fn decide(
        &mut self, output: Option<display::topology::Output>, device: Option<windows::Win32::Graphics::Direct3D11::ID3D11Device>,
        encoder: &mut Option<encoder::Encoder>, summary: &mut MonitorVideo,
    ) -> Result<(monitor::FormatReply, Option<Geometry>), ProbeError> {
        use monitor::FormatReply;
        let (worker, id) = (self.loss.worker, self.monitor.id);
        if self.prefix.epoch_cutoff(self.opening, ADMISSION_UNCLOSED)?.is_some() {
            return Ok((FormatReply::ChangedAgain, None));
        }
        if let Some(old) = encoder.take() {
            self.loss.release(old, summary, self.prefix);
        }
        let (Some(output), Some(device)) = (output, device) else {
            return Ok((FormatReply::Missing, None));
        };
        // A failed display read proves nothing: the capture owner retries
        // on its next topology tick (VID-9).
        let Some(actual) = display::resolve_matching(&self.monitor.key, &output) else {
            return Ok((FormatReply::ChangedAgain, None));
        };
        if summary.unavailable {
            // A known encoder failure cannot be retried by topology.
            // The WGC owner can still rebuild its native-only resources.
            return Ok((FormatReply::Ready { device, encoding: None, output }, None));
        }
        let next_geometry = geometry_for(&actual, self.monitor)?;
        let selected = self.select(&actual, output.adapter.into(), &next_geometry);
        let activated = match selected {
            Ok(activated) => activated,
            Err(failure) if failure.last.kind() == ProbeKind::ProbeInterrupted => {
                return Ok((FormatReply::ChangedAgain, None));
            }
            Err(failure) => {
                // No encoder qualifies for the new format: this monitor's
                // video is lost (§6.2 row 9); capture continues.
                report_rejected(worker, id, &failure.rejected, Some(self.prefix));
                self.loss.lose(summary, &failure.last, self.prefix);
                return Ok((FormatReply::Ready { device, encoding: None, output }, None));
            }
        };
        report_rejected(worker, id, &activated.rejected, Some(self.prefix));
        monitor::report_video_ready(worker, id, activated.encoding(), activated.rejected.len());
        let encoding = Self::install(activated, encoder, summary);
        Ok((FormatReply::Ready { device, encoding: Some(encoding), output }, Some(video_geometry(next_geometry, encoding.format))))
    }

    fn select(
        &mut self, actual: &display::Monitor, adapter: windows::Win32::Foundation::LUID, geometry: &Geometry,
    ) -> Result<encoder::Encoder, encoder::SelectError> {
        let (worker, id) = (self.loss.worker, self.monitor.id);
        let source = [geometry.source_size[0] as u32, geometry.source_size[1] as u32];
        let requested_fps = worker.config().profile().capture_pace().frames_per_second();
        // The matching output carries the adapter LUID read from `actual`.
        encoder::select(&actual.adapter, adapter, source, requested_fps,
            &mut |encoding| capture_probe(worker, id, self.probe, self.prefix, self.opening, encoding, false),
            &mut |attempt| worker.report_encoder_attempt(self.history, id, attempt))
    }

    fn install(
        activated: encoder::Encoder, encoder: &mut Option<encoder::Encoder>, summary: &mut MonitorVideo,
    ) -> gpu::Encoding {
        let encoding = activated.encoding();
        summary.fps = encoding.format.fps;
        summary.degraded |= encoding.software;
        *encoder = Some(activated);
        encoding
    }
}

impl encode::EncodeOwner for Video<'_> {
    #[cfg(test)]
    fn fixture_reject_input(&mut self, pts: i64) -> bool {
        let reject = self.fixture_replay.is_some_and(|(reject, _)| self.outstanding.back()
            .is_some_and(|pending| pending.pts == pts &&
                (pending.slot == reject || self.fixture_software.is_some() && pending.slot == reject + 1)));
        if reject { eprintln!("MF_INJECT pts={pts} MF_E_NOTACCEPTING"); }
        reject
    }

    #[cfg(feature = "dev-log")]
    fn input_id(&self, pts: i64) -> [u64; 3] {
        let slot = self.outstanding.back().filter(|s| s.pts == pts).map_or(self.progress.next, |s| s.slot);
        [self.id.0 as u64, self.opening.epoch.0, slot]
    }

    fn codec_wake(&self) -> Arc<channel::Wake> { self.selection.wake.clone() }

    fn owner_deadline(&mut self) -> Option<Instant> {
        self.cutoff.and_then(|_| self.segment_deadline())
    }

    fn observe_admission(&mut self) -> Result<bool, ProbeError> {
        self.intake()?;
        // A pause boundary can span sleep (D-5 A); the encoder watchdog restarts.
        let slept = self.suspends.slept(self.power.receive());
        if self.change.is_none() {
            self.change = self.changes.try_recv().ok();
        }
        let at = match self.admission(ADMISSION_UNCLOSED)? {
            EpochAdmission::Open(now) => {
                // Frames already reported the terminal loss. A normal capture
                // shutdown can also close the receiver after the cutoff.
                if self.loss.probes.is_closed() {
                    self.summary.unavailable = true;
                    return Err(unavailable("Video output closed during recording"));
                }
                now
            }
            EpochAdmission::Closed(boundary) => {
                if self.stop_expired() {
                    return Err(unavailable("The video segment drain deadline expired"));
                }
                boundary.time
            }
        };
        if !self.approval_break && self.preserve_rotation_part && self.rotation_overdue(at) {
            return Err(unavailable(ROTATION_IDR_MISSING));
        }
        Ok(slept)
    }

    fn next_frame(&mut self) -> Result<encode::Next, ProbeError> {
        crate::platform::windows::trace_result!(VideoNext, [self.id.0 as u64, self.opening.epoch.0, self.progress.next], {
        self.receive_withdrawals()?;
        let slot = self.timeline.slot(self.progress.next)?;
        #[cfg(test)]
        if let Some((_, end)) = self.fixture_replay {
            if slot.index == end { return Ok(encode::Next::End); }
            self.fixture_now = Some(slot.end);
        }
        if self.change_at_slot(slot) {
            return Ok(encode::Next::End);
        }
        let decision = match self.admit_slot(slot)? {
            ControlFlow::Continue(decision) => decision,
            ControlFlow::Break(next) => return Ok(next),
        };
        let SlotDecision { at, end, cutoff, .. } = decision;
        let expiry = SessionTimeUs(end.0.saturating_add(ELEVATED_FRAME_WAIT_US));
        let bans = self.policy.latest().bans.clone();
        let display_allowed = !slots::display_prohibited(&bans, self.opening.epoch, slot.start, end)
            .map_err(|error| io_error("Check video display interval", error))?;
        self.approval_break |= !display_allowed && (self.current.is_some() || !self.outstanding.is_empty());
        if self.approval_break {
            if !self.outstanding.is_empty() {
                return Ok(encode::Next::DrainPrefix);
            }
            self.finish_approval_prefix()?;
        }
        if self.rotation_overdue(slot.start) {
            self.preserve_rotation_part = true;
            return Err(unavailable(ROTATION_IDR_MISSING));
        }
        let current = self.capture_geometry.latest();
        let geometry = current.map(|current| current.id);
        let source_error = std::cell::RefCell::new(None);
        let approved = |frame: &Observation| {
            if frame.withdrawn
                || (frame.metadata.capture_source == crate::package::metadata::SelectedSourceKind::Elevated) != self.elevated {
                return false;
            }
            match source_permission(&bans, &frame.metadata) {
                Ok(decision) => decision,
                Err(error) => { *source_error.borrow_mut() = Some(error); false },
            }
        };
        let accepts = |frame: &Observation| geometry == Some(frame.metadata.geometry.id) && approved(frame);
        let available_before = if self.elevated { cutoff.map_or(expiry, |cut| cut.min(expiry)) } else { at };
        // Within one video format, a geometry epoch change keeps the pixel size
        // and format (DPI or position, ALG §9.3), so the repeat source survives
        // it and keeps its own geometry version. Size, rotation and format
        // changes reconfigure the encoder with a new selection.
        let repeatable = |frame: &Observation| frame.available < available_before && current.is_some_and(|current| {
            current.id.monitor == frame.metadata.geometry.id.monitor
                && current.bounds.size() == frame.metadata.geometry.bounds.size()
        }) && approved(frame);
        let retained_candidate = self.selection.candidate.as_ref().map(|frame| frame.metadata.id);
        self.selection.collect(self.opening.epoch, slot.start, end, available_before, &self.withdrawals.active, accepts, &mut self.summary.counters);
        if self.selection.candidate.as_ref().is_some_and(|frame| {
            retained_candidate == Some(frame.metadata.id) && !accepts(frame)
        }) {
            self.selection.candidate = None;
            self.summary.counters.frames_rejected = self.summary.counters.frames_rejected.saturating_add(1);
        }
        if self.selection.candidate.is_none()
            && self.selection.previous.as_ref().is_some_and(|frame| !repeatable(frame)) {
            self.selection.previous = None;
        }
        if let Some(error) = source_error.into_inner() {
            return Err(self.policy.live.as_ref().ok_or_else(|| unavailable("Missing live source authority"))?.failure(error));
        }
        let fresh = self.selection.candidate.take();
        let repeated = fresh.is_none();
        let captured = fresh.as_ref().map(|frame| frame.metadata.recv_t_us);
        if let Some(frame) = fresh {
            self.selection.previous = Some(frame);
        }
        let receipt = self.receipt(end, captured);
        let source = self.selection.previous.as_ref().map(|frame| slots::Source {
            metadata: &frame.metadata, change: frame.change, repeated,
        });
        let mut row = slots::Row::pending(self.id, self.opening.epoch, slot, at, receipt, source,
            (repeated && source.is_some()).then(|| self.evidence.late(slot.index)));
        row.limit_coverage(end);
        self.progress.next = self.progress.next.checked_add(1).ok_or_else(|| unavailable("The video slot count overflowed"))?;
        self.classify(&mut row, decision, display_allowed, geometry.is_some(), expiry, repeated);
        // The capture FIFO may still end in a hardware texture at the switch.
        // Keep the slot decision and never pass that surface to the software MFT.
        if self.progress.recovery == Recovery::AwaitIdr && self.encoding.is_some_and(|mode| mode.software)
            && self.selection.previous.as_ref().is_some_and(|frame| matches!(frame.input, encode::Input::Texture(_))) {
            self.selection.previous = None;
            if row.reason.is_none() { row.miss(slots::Missing::EncoderUnavailable); }
        }
        if row.reason.is_some() {
            self.stage_slot(row)?;
            return Ok(encode::Next::Advance);
        }
        self.submit_slot(row, slot, cutoff)
    
        })
    }

    fn withdraw_pending(&mut self, pts: i64) -> Result<bool, ProbeError> {
        // Only the stream's retained input can be withdrawn here. Older
        // outstanding slots belong to the transform and retire through output.
        self.receive_withdrawals()?;
        let pending = self.outstanding.back()
            .filter(|slot| slot.pts == pts)
            .ok_or_else(|| unavailable("The retained encoder input has no matching video slot"))?;
        let row = &self.publication.staged[&pending.slot];
        let prohibited = row.prohibited(&self.policy.latest().bans)
            .map_err(|error| io_error("Check retained video slot before encoder submission", error))?;
        if !prohibited && !row.withdrawn_for_repair { return Ok(false); }

        let pending = self.outstanding.pop_back().expect("the retained video slot was matched");
        self.force_pending &= !pending.forced;
        self.approval_break = true;
        self.summary.approval_suppressed += 1;
        self.publication.staged.get_mut(&pending.slot).unwrap().withdraw(slots::Missing::ApprovalSuppressed);
        self.publish_resolved()?;
        Ok(true)
    }

    fn prefix_drained(&mut self) -> Result<(), ProbeError> {
        self.finish_approval_prefix()
    }

    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        let pts = stage(unsafe { sample.GetSampleTime() }, "Read the encoded picture timestamp")?;
        let mut retired = 1;
        while self.outstanding.front().is_some_and(|pending| pending.pts < pts) {
            let Some(skipped) = self.outstanding.pop_front() else { break };
            self.force_pending &= !skipped.forced;
            self.resolve_skipped(skipped.slot, slots::Missing::EncoderSkipped)?;
            retired += 1;
        }
        let key = self.outstanding.front().filter(|pending| pending.pts == pts)
            .ok_or_else(|| unavailable("The encoder produced a frame outside the submitted slot prefix"))?.slot;
        let row = &self.publication.staged[&key];
        if row.withdrawn_for_repair || row.prohibited(&self.policy.latest().bans)
            .map_err(|error| io_error("Check the encoded slot", error))? {
            // Later MFT outputs may reference this picture. Keep decoder
            // dependencies until the normal per-picture repair and drain.
            self.approval_break = true;
        }
        let boundary_due = self.segment_age(row.pts_us).is_none_or(|age| age >= ROTATION_US);
        if boundary_due && self.current.is_some() {
            self.preserve_rotation_part = true;
        }
        let awaiting = self.progress.recovery == Recovery::AwaitIdr;
        let boundary_error = |error: ProbeError| if awaiting { error.with_kind(ProbeKind::EncoderStream) } else { error };
        let media = if boundary_due {
            let media = stage(unsafe { transform.GetOutputCurrentType(0) }, "Read the H.264 media type").map_err(boundary_error)?;
            self.headers.read_media_type(&media).map_err(boundary_error)?;
            Some(media)
        } else {
            None
        };
        let picture = self.headers.inspect(sample).map_err(boundary_error)?;
        if picture.b_slice {
            return Err(boundary_error(unavailable("The H.264 encoder returned a B-frame")));
        }
        if let Some(media) = media {
            if picture.idr {
                let sequence = self.headers.segment_header(&picture).map_err(boundary_error)?;
                encoder::signal_color(&media)?;
                // The boundary IDR starts the next writer while PNG closes the preceding part.
                self.preserve_rotation_part = false;
                let rotating = self.current.is_some();
                self.finish_current(SegmentEnd::Rotation)?;
                let id = next_capture_segment(self.progress.segment_number)
                    .ok_or_else(|| unavailable("The MP4 segment index overflowed"))?;
                self.progress.segment_number = id.0;
                let path = self.layout.path(ArtifactKind::VideoSegment { monitor: self.id, segment: id });
                stage(unsafe { media.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &sequence) },
                    "Attach verified SPS and PPS to the new MP4 stream")?;
                let gpu::Encoding { format, software } = self.encoding.ok_or_else(|| unavailable("The segment encoding mode is unavailable"))?;
                let row = &self.publication.staged[&key];
                let encoding = SegmentEncoding {
                    admission_epoch: row.admission_epoch,
                    first_frame: row.frame_id.ok_or_else(|| unavailable("The segment first frame has no capture identity"))?,
                    first_geometry: row.geometry_version.ok_or_else(|| unavailable("The segment first frame has no geometry identity"))?,
                    fps: format.fps, software,
                    configured_peak_bitrate: format.bitrate(),
                    configured_mean_bitrate: format.mean_bitrate(),
                    capacity: capacity_for(format.fps),
                    slot_decision_grace_us: 0,
                    rejected_encoders: self.rejected_encoders.clone(),
                };
                self.current = Some(Segment::open(id, row.pts_us, pts, encoding, mp4::Recording::open(&media, &path)?));
                if rotating { self.frames.rotation.send(()); }
                devlog!("video", "segment opened m{} s{} start_us={} epoch={} software={software}",
                    self.id.0, id.0, row.pts_us.0, row.admission_epoch.0);
            } else if self.current.is_none() {
                return Err(boundary_error(unavailable("The first encoded frame is not an IDR")));
            }
        }
        let pending = self.outstanding.pop_front().expect("matched output slot");
        self.force_pending &= !pending.forced;
        self.current.as_mut().ok_or_else(|| unavailable("The MP4 segment is unavailable"))?
            .push(pending, sample, picture.idr, &self.publication.staged)?;
        // The first push into a new segment follows IDR and SPS/PPS verification.
        if self.progress.recovery == Recovery::AwaitIdr {
            self.progress.recovery = Recovery::Normal;
            monitor::report_video_ready(self.worker, self.id, self.encoding.expect("open segment encoding"), self.rejected_encoders.len());
        }
        Ok(retired)
    }
}

impl Video<'_> {
    /// Keep the timeline, selection and publication owner across a local MFT restart.
    fn run_encoder(&mut self, encoder: &mut Option<encoder::Encoder>,
        history: &mut crate::package::metadata::EncoderNegotiation) -> Result<(), ProbeError> {
        while !self.summary.unavailable {
            if self.progress.recovery == Recovery::Software {
                if let Some(old) = encoder.take() {
                    self.loss.release(old, self.summary, self.input_prefix);
                    if self.summary.unavailable { break; }
                }
                if self.recovery_boundary()? { break; }
                if !self.start_software(encoder, history)? { break; }
            }
            let Some(active) = encoder.as_ref() else { break };
            if self.progress.recovery == Recovery::Reactivate {
                if self.recovery_boundary()? { break; }
                let old = encoder.take().expect("active hardware encoder");
                let (worker, id) = (self.worker, self.id);
                let next = match old.reactivate(&mut |attempt| worker.report_encoder_attempt(history, id, attempt)) {
                    Ok(next) => next,
                    Err(error) if error.kind() != ProbeKind::EncoderReleaseFailed => {
                        self.progress.recovery = Recovery::Software;
                        continue;
                    }
                    Err(error) => {
                        self.loss.lose(self.summary, &error, self.input_prefix);
                        break;
                    }
                };
                *encoder = Some(next);
                self.progress.recovery = Recovery::AwaitIdr;
                if self.recovery_boundary()? { break; }
                continue;
            }
            match encode::record(active, self) {
                Err(error) if fails_attempt(&error) => return Err(error),
                Err(error) => {
                    if let Some(next) = self.recovery_for(&error, active.software()) {
                        self.interrupt_encoder(&error, next)?;
                        if !self.summary.unavailable { continue; }
                    } else {
                        self.loss.lose(self.summary, &error, self.input_prefix);
                    }
                }
                Ok(_) if self.preserve_rotation_part => {
                    self.loss.lose(self.summary, &unavailable("The H.264 encoder drained without a verified rotation IDR"), self.input_prefix);
                }
                Ok(_) => {}
            }
            break;
        }
        Ok(())
    }

    fn recovery_for(&self, error: &ProbeError, software: bool) -> Option<Recovery> {
        if error.kind() != ProbeKind::EncoderStream || software || self.preserve_rotation_part || self.summary.unavailable {
            return None;
        }
        match self.progress.recovery {
            Recovery::Normal => Some(Recovery::Reactivate),
            Recovery::AwaitIdr => Some(Recovery::Software),
            Recovery::Reactivate | Recovery::Software => None,
        }
    }

    fn interrupt_encoder(&mut self, error: &ProbeError, next: Recovery) -> Result<(), ProbeError> {
        self.progress.recovery = next;
        let failure = Failure::new(FailureComponent::Video, error.stage, error.source.as_ref().map(|e| e.code().0));
        self.worker.report_health(HealthKind::VideoFailure, failure, Some(self.id), false, Some(self.input_prefix));
        self.close_open_segment(slots::Missing::EncoderUnavailable)?;
        self.headers = h264::Headers::default();
        self.approval_break = false;
        Ok(())
    }

    fn check_selection(&mut self) -> Result<(), ProbeError> {
        if self.change.is_none() { self.change = self.changes.try_recv().ok(); }
        if self.change.is_some() || self.loss.probes.is_closed()
            || self.input_prefix.epoch_cutoff(self.opening, ADMISSION_UNCLOSED)?.is_some() {
            return Err(encoder::interruption());
        }
        Ok(())
    }

    fn software_probe(&mut self, encoding: gpu::Encoding) -> Result<encode::Input, ProbeError> {
        #[cfg(test)]
        if self.fixture_software.is_some() {
            return encoder::probe_input(&super::event_api_tests::device(), encoding);
        }
        capture_probe(self.worker, self.id, self.loss.probes, self.input_prefix, self.opening, encoding, true)
    }

    fn start_software(&mut self, encoder: &mut Option<encoder::Encoder>,
        history: &mut crate::package::metadata::EncoderNegotiation) -> Result<bool, ProbeError> {
        let (worker, id) = (self.worker, self.id);
        let source = self.geometry.source_size.map(|side| side as u32);
        let selected = encoder::qualify_software(source, &mut |candidate| {
            self.check_selection()?;
            let input = self.software_probe(candidate.encoding())?;
            encoder::self_check(candidate, input, Some((self.selection.wake.clone(), &mut || self.check_selection())))
        }, &mut |attempt| worker.report_encoder_attempt(history, id, attempt));
        if self.recovery_boundary()? {
            if let Ok(candidate) = selected { self.loss.release(candidate, self.summary, self.input_prefix); }
            return Ok(false);
        }
        let next = match selected {
            Ok(next) => next,
            Err(error) => {
                self.loss.lose(self.summary, &error, self.input_prefix);
                return Ok(false);
            }
        };
        self.apply_marks()?;
        if matches!(self.loss.probes.send_counted(encoder::Probe::InstallSoftware(next.encoding()), |_| ()), channel::Delivery::Closed) {
            self.loss.release(next, self.summary, self.input_prefix);
            self.loss.lose(self.summary, &unavailable("Install the software video converter"), self.input_prefix);
            return Ok(false);
        }
        let encoding = FormatOwner::install(next, encoder, self.summary);
        self.switch_to_software(encoding)?;
        Ok(true)
    }

    fn switch_to_software(&mut self, encoding: gpu::Encoding) -> Result<(), ProbeError> {
        self.encoding = Some(encoding);
        self.geometry = video_geometry(self.geometry.clone(), encoding.format);
        if encoding.format.fps != self.timeline.fps() {
            let first = self.progress.next;
            let origin = self.timeline.slot(first)?.start;
            self.timeline = slots::Timeline::new(origin, encoding.format.fps)?.with_first(first);
            self.capacity = capacity_for(encoding.format.fps);
            self.publication.staging_bound = self.capacity.staged_slots;
        }
        #[cfg(test)]
        if let Some(send) = &self.fixture_software {
            // The video-only fixture supplies the old tail and the first software
            // picture through the normal FIFO. Capture is exercised separately.
            let mut frame = self.selection.previous.clone().expect("prior hardware frame");
            for index in self.progress.next..self.progress.next + 2 {
                let at = self.timeline.slot(index)?.start;
                if index > self.progress.next {
                    frame.input = encoder::probe_input(&super::event_api_tests::device(), encoding)?;
                }
                frame.metadata.id.sequence = crate::protocol::FrameSequence(index + 1);
                frame.metadata.source_t_us = at;
                frame.metadata.recv_t_us = at;
                frame.available = at;
                send.send(frame.clone());
            }
        }
        self.selection.previous = None;
        self.selection.candidate = None;
        self.rejected_encoders.clear();
        self.progress.recovery = Recovery::AwaitIdr;
        Ok(())
    }

    /// Check the existing admission and format boundaries on both sides of
    /// the native call. Only cover slots elapsed by the sampled time.
    fn recovery_boundary(&mut self) -> Result<bool, ProbeError> {
        self.intake()?;
        if self.change.is_none() { self.change = self.changes.try_recv().ok(); }
        let limit = match self.admission(ADMISSION_UNCLOSED)? {
            EpochAdmission::Closed(cut) => self.timeline.closed_prefix(cut.time)?,
            EpochAdmission::Open(_) if self.change.is_some() => {
                // A genuine format transition owns its existing slot boundary.
                self.complete_unavailable(slots::Missing::EncoderUnavailable)?;
                return Ok(true);
            }
            EpochAdmission::Open(now) => self.timeline.containing(now)?,
        };
        while self.progress.next < limit {
            let slot = self.timeline.slot(self.progress.next)?;
            self.publish_unavailable(slot, slots::Missing::EncoderUnavailable)?;
            self.progress.next += 1;
        }
        Ok(self.cutoff.is_some())
    }

    /// Resolve the inputs the encoder did not return and close the open
    /// segment. A segment interrupted during IDR rotation is not published:
    /// its `.part` stays and the lost video resolves its rows. It is a
    /// required finalization failure only once the Stop deadline expired
    /// (§6.2 rows 9 and 2).
    fn close_open_segment(&mut self, missing: slots::Missing) -> Result<(), ProbeError> {
        self.skip_outstanding(missing)?;
        self.force_pending = false;
        if self.preserve_rotation_part {
            if let Some(segment) = self.current.take() {
                devlog!("video", "segment interrupted during IDR rotation m{} s{} left unpublished", self.id.0, segment.id.0);
                if self.elevated {
                    segment.discard()?;
                }
                if self.stop_expired() {
                    self.progress.required_finalization_failure.get_or_insert(ROTATION_PART_UNPUBLISHED);
                }
            }
        } else if let Err(error) = self.finish_current(SegmentEnd::EncoderEnd) {
            if fails_attempt(&error) {
                return Err(error);
            }
            self.loss.lose(self.summary, &error, self.input_prefix);
        }
        Ok(())
    }

    /// This epoch's admission. A closing of this epoch records the cutoff;
    /// any other admission fails with `otherwise`.
    fn admission(&mut self, otherwise: &'static str) -> Result<EpochAdmission, ProbeError> {
        if let Some(boundary) = self.input_prefix.epoch_cutoff(self.opening, otherwise)? {
            self.cutoff = Some(boundary);
            return Ok(EpochAdmission::Closed(boundary));
        }
        #[cfg(test)]
        if let Some(at) = self.fixture_now { return Ok(EpochAdmission::Open(at)); }
        let now = clock::qpc()?;
        if now < self.opening.qpc { return Err(unavailable("QPC moved backward before the opening boundary")); }
        Ok(EpochAdmission::Open(self.clock.time(now)?))
    }

    /// The open segment's span from its start to `at`.
    fn segment_age(&self, at: SessionTimeUs) -> Option<i64> {
        self.current.as_ref().map(|segment| at.0.saturating_sub(segment.start.0))
    }

    fn rotation_overdue(&self, at: SessionTimeUs) -> bool {
        self.segment_age(at).is_some_and(|age| age > ROTATION_US + IDR_ALLOWANCE_US)
    }

    /// The decision point of `slot`, or the encoder step while it cannot be
    /// decided: an open epoch decides a slot once it ended, a closed one at
    /// its cutoff.
    fn admit_slot(&mut self, slot: slots::Slot) -> Result<ControlFlow<encode::Next, SlotDecision>, ProbeError> {
        let decision = match self.admission(ADMISSION_UNCLOSED)? {
            EpochAdmission::Open(now) => {
                if now < slot.end {
                    let remaining = Duration::from_micros(slot.end.0.saturating_sub(now.0).unsigned_abs());
                    return Ok(ControlFlow::Break(encode::Next::Wait(Some(Instant::now() + remaining))));
                }
                SlotDecision { slot, at: now, end: slot.end, cutoff: None }
            }
            EpochAdmission::Closed(boundary) => {
                if slot.start >= boundary.time {
                    return Ok(ControlFlow::Break(encode::Next::End));
                }
                SlotDecision { slot, at: boundary.time, end: slot.end.min(boundary.time), cutoff: Some(boundary.time) }
            }
        };
        Ok(ControlFlow::Continue(decision))
    }

    /// Record why a decided slot has no encoded picture, if it has none.
    fn classify(
        &mut self, row: &mut slots::Row, decision: SlotDecision, approved: bool, geometry_known: bool,
        expiry: SessionTimeUs, repeated: bool,
    ) {
        let SlotDecision { slot, at, cutoff, .. } = decision;
        if !approved {
            // An admitted picture can repeat only within this uninterrupted run.
            self.selection.previous = None;
            self.summary.approval_suppressed += 1;
            row.withdraw(slots::Missing::ApprovalSuppressed);
        } else if !geometry_known || (self.selection.missing && cutoff.is_none()) {
            row.miss(slots::Missing::CaptureUnavailable);
        } else if !self.elevated && slot.end.0 < at.0.saturating_sub(slot.end.0 - slot.start.0)
            || self.elevated && at > expiry
        {

        #[cfg(feature = "dev-log")]
        crate::platform::windows::video_diagnostics::owner_record(crate::platform::windows::video_diagnostics::Stage::VideoLate, Duration::from_micros(at.0.saturating_sub(slot.end.0).max(0) as u64), [self.id.0 as u64, self.opening.epoch.0, slot.index]);
            row.miss(slots::Missing::QueuePressure);
        } else if repeated && let Some(pressure) = self.evidence.pressure(slot.index) {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_record(
                crate::platform::windows::video_diagnostics::Stage::VideoConversionEvidence,
                Duration::ZERO, [self.id.0 as u64, self.opening.epoch.0, slot.index]);
            row.miss(pressure);
        } else if self.selection.previous.is_none() {
            row.miss(slots::Missing::BeforeFirstFrame);
        }
    }

    /// Stage a slot with a picture and submit that picture to the encoder,
    /// forcing an IDR when the open segment is due to rotate.
    fn submit_slot(&mut self, row: slots::Row, slot: slots::Slot, cutoff: Option<SessionTimeUs>) -> Result<encode::Next, ProbeError> {
        let input = self.selection.previous.as_ref()
            .ok_or_else(|| unavailable("The selected video slot has no input frame"))?.input.clone();
        let pts = slot.pts()?;
        let duration = slot.duration(cutoff)?;
        let due = self.segment_age(slot.start).is_none_or(|age| age >= ROTATION_US);
        let force_idr = due && !self.force_pending;
        self.force_pending |= force_idr;
        if self.current.is_some() && force_idr {
            self.preserve_rotation_part = true;
        }
        // Staging applies withdrawals to the sole row before submission.
        let key = row.slot;
        self.stage_slot(row)?;
        self.outstanding.push_back(RecordedSlot { slot: key, pts, duration, forced: force_idr });
        Ok(encode::Next::Frame(encode::Picture { input, pts, duration, force_idr }))
    }

    /// Inputs the encoder did not produce become explicit missing slots.
    fn skip_outstanding(&mut self, reason: slots::Missing) -> Result<(), ProbeError> {
        while let Some(skipped) = self.outstanding.pop_front() {
            self.resolve_skipped(skipped.slot, reason)?;
        }
        Ok(())
    }

    fn resolve_skipped(&mut self, slot: u64, reason: slots::Missing) -> Result<(), ProbeError> {
        let row = self.publication.staged.get_mut(&slot)
            .ok_or_else(|| unavailable("The skipped input has no staged slot"))?;
        if row.prohibited(&self.policy.latest().bans).map_err(|error| io_error("Check skipped picture", error))? {
            self.summary.approval_suppressed += 1;
            row.withdraw(slots::Missing::ApprovalSuppressed);
        } else {
            row.miss(reason);
        }
        self.publish_resolved()
    }

    fn finish_approval_prefix(&mut self) -> Result<(), ProbeError> {
        // The MFT either had no pending input or completed its drain.
        self.skip_outstanding(slots::Missing::EncoderSkipped)?;
        self.finish_current(SegmentEnd::ApprovalGap)?;
        self.approval_break = false;
        self.force_pending = false;
        self.preserve_rotation_part = false;
        Ok(())
    }

    fn close_reason(&mut self, end: SegmentEnd) -> &'static str {
        match end {
            SegmentEnd::Rotation => "rotation",
            SegmentEnd::ApprovalGap => "approval_gap",
            SegmentEnd::EncoderEnd => self.end_reason(),
        }
    }

    /// Why the encoder loop ended, for the development log: a lost video, a
    /// format change, Stop, or a pause.
    fn end_reason(&mut self) -> &'static str {
        if self.summary.unavailable {
            "loss"
        } else if matches!(self.progress.recovery, Recovery::Reactivate | Recovery::Software) {
            "encoder_interrupted"
        } else if self.change_ready {
            "format_change"
        } else if self.cutoff.is_some_and(|cutoff| self.input_prefix.stop_receipt() == Some(cutoff)) {
            "stop"
        } else {
            "pause"
        }
    }

    fn finish_current(&mut self, end: SegmentEnd) -> Result<(), ProbeError> {
        crate::platform::windows::trace_result!(VideoClose, [self.id.0 as u64, self.opening.epoch.0, self.progress.next], {
        if let Some(segment) = self.current.take() {
            let segment_id = segment.id.0;
            let closed = match segment.close(self.id, self.geometry.clone(), &self.policy.latest().bans, &mut self.publication.staged) {
                Ok(closed) => closed,
                Err(error) => {
                    devlog!("video", "segment close failed m{} s{segment_id} stage={:?} kind={:?} error={:?}", self.id.0, error.stage, error.kind,
                        error.to_string());
                    // Only the Stop deadline makes an unclosed segment a
                    // required finalization failure; any other close
                    // failure loses this monitor's video (§6.2 rows 9 and 2).
                    if error.kind() == ProbeKind::PublicationDeadline || self.stop_expired() {
                        self.progress.required_finalization_failure.get_or_insert(error.stage);
                    }
                    return Err(error);
                }
            };
            match closed {
                Closed::Resolved(last) => {
                    devlog!("video", "segment closed m{} s{segment_id} reason={}", { self.id.0 }, self.close_reason(end));
                    self.frames.mark_segment_end(last.and_then(|key| self.publication.staged.get_mut(&key)).into_iter());
                    self.publish_resolved()?;
                }
                Closed::Part { pending, job, last } => {
                    self.frames.mark_segment_end(self.publication.staged.get_mut(&last).into_iter());
                    let (destination, reply) = channel::channel_with_capacity(self.lane.wake.clone(), 1);
                    self.publish_packet(Some((pending, reply)))?;
                    self.finish.finish_to(job, FinishReply {
                        destination,
                        reports: self.loss.reports.cloned(), probes: self.loss.probes.clone(),
                    });
                }
            }
        }
        Ok(())
    
        })
    }

    /// No frame of a closed epoch arrives after its pause, so its late flags
    /// are final. Fix them before carrying the rows: across the paused range
    /// their evidence cells can be reused by later slots.
    fn freeze_late(&mut self) {
        let publication = &mut *self.publication;
        let rows = publication.staged.values_mut();
        for row in rows.filter(|row| row.repeated == Some(true)) {
            row.late = Some(self.evidence.late(row.slot));
        }
    }

    fn segment_deadline(&mut self) -> Option<Instant> {
        self.worker.capture_drain_limits(self.input_prefix.latest_limits()).segment
    }

    fn stop_expired(&mut self) -> bool {
        self.segment_deadline().is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn publish_paused(&mut self, closed: AdmissionBoundary) -> Result<bool, ProbeError> {
        self.publish_resolved()?;
        if self.publication.staged.is_empty() {
            self.lane.mark.close(closed);
            return Ok(false);
        }
        Ok(true)
    }

    /// Only the merge key is monotone. Row::pending retains the actual receipt.
    fn receipt(&self, end: SessionTimeUs, captured: Option<SessionTimeUs>) -> SessionTimeUs {
        let at = captured.unwrap_or(end);
        self.publication.last_receipt.map_or(at, |last| last.max(at))
    }

    fn stage_slot(&mut self, row: slots::Row) -> Result<(), ProbeError> {
        if row.slot < self.publication.published_through || self.publication.staged.contains_key(&row.slot) {
            return Err(unavailable("The staged video slot prefix contained a duplicate"));
        }
        if self.publication.staged.len() as u64 >= self.publication.staging_bound {
            return Err(unavailable(STAGING_OVERFLOW).with_kind(ProbeKind::StagingOverflow));
        }
        // A later staged slot cannot advance a blocked head. A resolved
        // head advances its mark only after sending the corresponding rows.
        let new_head = self.publication.staged.is_empty() && !row.encoded && row.reason.is_none()
            && row.receipt != self.publication.floor(self.opening);
        self.publication.last_receipt = Some(row.receipt);
        self.publication.staged.insert(row.slot, row);
        self.publish_resolved()?;
        if new_head { self.publication.publish_mark(self.opening, &self.lane.mark); }
        Ok(())
    }

    fn publish_resolved(&mut self) -> Result<(), ProbeError> {
        self.publish_packet(None)
    }

    // Output retires earlier skipped PTS before rotation. Encoder drain
    // resolves outstanding inputs before close, so one prefix owns the part.
    fn publish_packet(&mut self, media: Option<(Verifying, channel::Receiver<FinishMessage>)>) -> Result<(), ProbeError> {
        self.apply_marks()?;
        self.receive_withdrawals()?;
        let publication = &mut *self.publication;
        let first = publication.published_through;
        let mut rows = Vec::new();
        loop {
            if let Some(&(first, end)) = publication.paused_slots.front() && publication.published_through >= first {
                publication.published_through = publication.published_through.max(end);
                publication.paused_slots.pop_front();
                continue;
            }
            if !publication.staged.get(&publication.published_through).is_some_and(|row| row.encoded || row.reason.is_some()) {
                break;
            }
            let mut row = publication.staged.remove(&publication.published_through)
                .ok_or_else(|| unavailable("The resolved video slot is unavailable"))?;
            if !row.encoded && row.source_t_us.is_some() && row.prohibited(&self.policy.latest().bans)
                .map_err(|error| io_error("Check the resolved slot", error))? {
                row.withdraw(slots::Missing::ApprovalSuppressed);
            }
            // A closed epoch's flags were fixed at its pause (`freeze_late`).
            if row.repeated == Some(true) && row.admission_epoch == self.opening.epoch {
                row.late = Some(self.evidence.late(row.slot));
            }
            if !row.encoded { row.published_t_us = Some(self.clock.time(clock::qpc()?)?); }
            row.decision_grace_us = Some(0);
            let (epoch, encoded, reason, pts) = (row.admission_epoch, row.encoded, row.reason, row.pts_us);
            let (repeated, late) = (row.repeated == Some(true), row.late == Some(true));
            rows.push(row);
            publication.published_through += 1;
            self.summary.slots += 1;
            let present = reason.is_none_or(|reason| !matches!(reason, slots::Missing::MonitorMissing | slots::Missing::ApprovalSuppressed));
            self.summary.note_interval(epoch, present, encoded, pts, 0);
            let counts = &mut self.summary.counters;
            if let Some(reason) = reason {
                *counts.missing_by_reason.entry(reason).or_default() += 1;
            } else if encoded {
                counts.indexed_encoded += 1;
                counts.repeated += u64::from(repeated);
                counts.changed_frame_arrived_late += u64::from(late);
            }
        }
        if !rows.is_empty() {
            let (media, reply) = match media {
                Some((part, reply)) => (vec![part], Some(reply)),
                None => (Vec::new(), None),
            };
            // Advance history only with a real packet. Frames owns the
            // unresolved prefix until completion, append and registration.
            let last = rows.last().unwrap();
            let guard_us = (super::repair::REPAIR_GUARD_100NS + 9) / 10;
            let horizon = SessionTimeUs(last.pts_us.0.saturating_sub(guard_us));
            let mut held: Vec<_> = self.selection.previous.iter().chain(self.selection.candidate.iter())
                .chain(self.selection.future.iter())
                .map(|frame| frame.metadata.retained_source())
                .filter(|(_, bounds)| bounds.earliest < horizon).collect();
            if let Some(first) = publication.staged.values().next()
                && let Some(source) = first.source_t_us {
                let width = first.source_uncertainty_us.map_or(0, |width| width.0);
                held.push((first.admission_epoch, crate::package::revocation::timeline::Bounds {
                    earliest: SessionTimeUs(source.0.saturating_sub_unsigned(width)),
                    latest: SessionTimeUs(source.0.saturating_add_unsigned(width)),
                }));
            }
            let progress = Some(self.policy.video_progress(last.admission_epoch, horizon, held));
            let packet = frames::Packet { progress, reply, rows, media, live: self.policy.live.as_ref().cloned() };
            self.lane.send_packet(packet)?;
        }
        if publication.staged.is_empty() {
            publication.staging_bound = self.capacity.staged_slots;
        }
        if publication.published_through != first {
            publication.publish_mark(self.opening, &self.lane.mark);
        }
        Ok(())
    }

    /// close_open_segment dispatched the last FinishJob. No remote owner can
    /// resolve another slot. The caller checks the complete prefix immediately.
    fn drain_lane(&mut self) -> Result<(), ProbeError> {
        self.intake()?;
        self.publish_resolved()
    }

    fn change_at_slot(&mut self, slot: slots::Slot) -> bool {
        let ready = self.change.as_ref().is_some_and(|change| slot.start >= change.at)
            && self.cutoff.is_none_or(|cutoff| slot.start < cutoff.time);
        self.change_ready |= ready;
        ready
    }

    fn receive_withdrawals(&mut self) -> Result<(), ProbeError> {
        for _ in 0..channel::CAPACITY {
            let Ok(withdrawal) = self.withdrawals.receive.try_recv() else { break; };
            self.withdrawals.active.insert(withdrawal.id, withdrawal.captured);
            // Staging spans native submission, muxing and verification. The
            // received decision belongs to every held use of this exact source.
            for row in self.publication.staged.values_mut() {
                if row.frame_id == Some(withdrawal.id) {
                    row.withdrawn_for_repair = true;
                    self.approval_break |= row.reason.is_none();
                }
            }
            for frame in self.selection.previous.iter_mut().chain(self.selection.candidate.iter_mut())
                .chain(self.selection.future.iter_mut()) {
                if frame.metadata.id == withdrawal.id { frame.withdrawn = true; }
            }
        }
        if Instant::now() >= self.withdrawals.cleanup_at {
            let now = self.clock.time(clock::qpc()?)?;
            let period = super::live_repair::CLEANUP_INTERVAL;
            self.withdrawals.active.expire(super::live_repair::cleanup_before(now));
            self.withdrawals.cleanup_at = Instant::now() + period;
        }
        Ok(())
    }

    fn apply_marks(&mut self) -> Result<(), ProbeError> {
        if self.progress.recovery == Recovery::Software && !self.summary.unavailable {
            let at = self.timeline.slot(self.progress.next)?.start;
            self.marks.apply_before(self.opening.epoch, self.timeline, self.evidence, Some(at))
        } else {
            self.marks.apply(self.opening.epoch, self.timeline, self.evidence)
        }
    }

    fn intake(&mut self) -> Result<(), ProbeError> {
        self.apply_marks()?;
        self.receive_withdrawals()?;
        Ok(())
    }

    fn complete_unavailable(&mut self, reason: slots::Missing) -> Result<(), ProbeError> {
        for row in self.publication.staged.values_mut() {
            if !row.encoded && row.reason.is_none() {
                row.miss(if self.preserve_rotation_part { slots::Missing::SegmentUnpublished } else { reason });
            }
        }
        self.publish_resolved()?;
        for index in self.publication.published_through.max(self.timeline.first())..self.progress.next {
            if index >= self.publication.published_through && !self.publication.staged.contains_key(&index) {
                let slot = self.timeline.slot(index)?;
                self.publish_unavailable(slot, reason)?;
            }
        }
        loop {
            self.intake()?;
            if self.change.is_none() { self.change = self.changes.try_recv().ok(); }
            let slot = self.timeline.slot(self.progress.next)?;
            match self.admission("Unavailable video did not receive its admission cutoff")? {
                EpochAdmission::Closed(boundary) => {
                    if self.progress.next >= self.timeline.closed_prefix(boundary.time)? {
                        return Ok(());
                    }
                }
                EpochAdmission::Open(now) => {
                    if self.change_at_slot(slot) { return Ok(()); }
                    if now < slot.end {
                        self.selection.wait(Some(Instant::now() + Duration::from_micros(slot.end.0.saturating_sub(now.0).unsigned_abs())));
                        continue;
                    }
                }
            }
            self.publish_unavailable(slot, reason)?;
            self.progress.next += 1;
        }
    }

    fn publish_unavailable(&mut self, slot: slots::Slot, reason: slots::Missing) -> Result<(), ProbeError> {
        let decided = self.clock.time(clock::qpc()?)?;
        let end = self.cutoff.map_or(slot.end, |cutoff| slot.end.min(cutoff.time));
        let receipt = self.receipt(end, None);
        let mut row = slots::Row::pending(self.id, self.opening.epoch, slot, decided, receipt, None, None);
        if reason == slots::Missing::EncoderUnavailable && !self.summary.unavailable
            && slots::display_prohibited(&self.policy.latest().bans, self.opening.epoch, slot.start, end)
                .map_err(|error| io_error("Check video display interval", error))? {
            self.selection.previous = None;
            self.summary.approval_suppressed += 1;
            row.withdraw(slots::Missing::ApprovalSuppressed);
        } else {
            row.miss(reason);
        }
        self.stage_slot(row)
    }
}

pub(super) fn empty_summary(monitor: MonitorId, fps: u32, degraded: bool) -> MonitorVideo {
    MonitorVideo {
        monitor, fps, degraded,
        slots: 0, encoded: 0, repaired_samples: None, approval_suppressed: 0, unavailable: false, counters: Default::default(), segments: Vec::new(),
        intervals_without_video: 0, short_intervals_without_video: 0, open_interval: None,
    }
}

#[cfg(test)]
mod ordinary_closing_tests {
    use super::*;
    use crate::protocol::{QpcFrequency, QpcTick, WindowId, ipc::ProcessInstance};
    use super::super::{context::identity::WindowProcess, controller::Receipt};
    use std::num::{NonZeroU32, NonZeroU64};

    #[test]
    fn frames_lane_eviction_continues_but_disconnect_fails_attempt() {
        let id = MonitorId(1);
        let (frames, receiver) = Frames::fixture(id);
        let lane = frames.lane(id).unwrap_or_else(|e| panic!("{e}"));
        let packet = || frames::Packet { progress: None, reply: None, rows: Vec::new(), media: Vec::new(), live: None };
        for _ in 0..=channel::CAPACITY {
            lane.send_packet(packet()).unwrap_or_else(|e| panic!("{e}"));
        }
        assert_eq!(receiver.depth(), channel::CAPACITY);
        #[cfg(feature = "dev-log")]
        assert_eq!(lane.rows.counts().evicted, 1);
        drop(receiver);
        let Err(error) = lane.send_packet(packet()) else { panic!("closed lane accepted a packet") };
        assert_eq!(error.kind(), ProbeKind::FramesLaneClosed);
        assert!(fails_attempt(&error));
    }

    #[test]
    fn future_frame_leaves_successors_in_transport() {
        use crate::capture::frame::{CaptureColor, FrameExtent, MonitorGeometry};
        use crate::protocol::{CaptureEpoch, FrameId, FrameSequence, GeometryEpoch, GeometryId, PhysicalRect};
        let id = MonitorId(1);
        let epoch = AdmissionEpoch(1);
        let frame = |source| Observation {
            withdrawn: false,
            input: encode::Input::Memory(Arc::from([0_u8; 6])),
            metadata: FrameMetadata {
            capture_source: crate::package::metadata::SelectedSourceKind::Ordinary,
                id: FrameId { monitor: id, epoch: CaptureEpoch(1), sequence: FrameSequence(source as u64) },
                geometry: MonitorGeometry { id: GeometryId { monitor: id, epoch: GeometryEpoch(1) },
                    bounds: PhysicalRect::new(0, 0, 2, 2).unwrap(), dpi_x: None, dpi_y: None },
                admission: epoch, approval_generation: None,
                source_t_us: SessionTimeUs(source), recv_t_us: SessionTimeUs(source), source_uncertainty_us: None,
                color: CaptureColor::Sdr, extent: FrameExtent::new(2, 2).unwrap(),
            },
            available: SessionTimeUs(source), change: None,
        };
        let wake = Arc::<channel::Wake>::default();
        let (send, mut receive) = channel::channel(wake.clone());
        let withdrawals = super::super::live_repair::Withdrawals::default();
        let mut selection = Selection { receive: &mut receive, wake: &wake, future: Some(frame(110)),
            candidate: None, previous: None, missing: false };
        for at in [120, 130, 140] { send.send(frame(at)); }
        let mut counters = VideoCounters::default();
        selection.collect(epoch, SessionTimeUs(0), SessionTimeUs(100), SessionTimeUs(200), &withdrawals, |_| true, &mut counters);
        assert!(selection.candidate.is_none());
        assert_eq!(selection.receive.depth(), 3);
        selection.collect(epoch, SessionTimeUs(100), SessionTimeUs(200), SessionTimeUs(200), &withdrawals, |_| true, &mut counters);
        assert_eq!(selection.candidate.as_ref().unwrap().metadata.source_t_us, SessionTimeUs(140));
        let mut stale = frame(145);
        stale.metadata.admission = AdmissionEpoch(epoch.0 - 1);
        send.send(stale);
        let other = counters.frames_other_epoch;
        send.send(frame(150));
        send.send(frame(200));
        selection.collect(epoch, SessionTimeUs(100), SessionTimeUs(200), SessionTimeUs(200),
            &withdrawals, |_| false, &mut counters);
        assert_eq!(selection.candidate.as_ref().unwrap().metadata.source_t_us, SessionTimeUs(140));
        assert_eq!(counters.frames_other_epoch, other + 1);
        assert_eq!(selection.future.as_ref().unwrap().metadata.source_t_us, SessionTimeUs(200));
        // Closing exactly at the candidate timestamp excludes it from [100, 140).
        let rejected = counters.frames_rejected;
        selection.collect(epoch, SessionTimeUs(100), SessionTimeUs(140), SessionTimeUs(200),
            &withdrawals, |_| true, &mut counters);
        assert!(selection.candidate.is_none());
        assert_eq!(counters.frames_rejected, rejected + 1);
        // A pre-cutoff source whose conversion completed exactly at the cutoff is also too late.
        let mut converted = frame(120);
        converted.available = SessionTimeUs(140);
        selection.candidate = Some(converted);
        selection.collect(epoch, SessionTimeUs(100), SessionTimeUs(140), SessionTimeUs(140),
            &withdrawals, |_| true, &mut counters);
        assert!(selection.candidate.is_none());
        assert_eq!(counters.frames_rejected, rejected + 2);
        assert_eq!(counters.frames_other_epoch, other + 1);
        assert_eq!(selection.future.as_ref().unwrap().metadata.source_t_us, SessionTimeUs(200));

        let mut later = frame(150_000);
        later.metadata.admission = AdmissionEpoch(2);
        send.send(later);
        selection.retain_later(epoch, &mut counters.frames_other_epoch, &withdrawals);
        assert_eq!(counters.frames_other_epoch, other + 2);
        assert_eq!(selection.future.as_ref().unwrap().metadata.source_t_us, SessionTimeUs(150_000));
        selection.collect(AdmissionEpoch(2), SessionTimeUs(150_000), SessionTimeUs(160_000), SessionTimeUs(170_000),
            &withdrawals, |_| true, &mut counters);
        assert_eq!(selection.candidate.as_ref().unwrap().metadata.source_t_us, SessionTimeUs(150_000));
    }

    #[test]
    fn retained_ordinary_picture_drains_at_gap_and_restarts_with_idr() {
        for during_staging in [false, true] { retained_picture(during_staging, false, false); }
    }

    #[test]
    fn same_process_revision_keeps_the_encoder_prefix() {
        retained_picture(false, true, false);
    }

    #[test]
    fn new_visit_generation_keeps_admitted_picture_without_a_ban() {
        retained_picture(false, true, true);
    }

    fn retained_picture(during_staging: bool, harmless: bool, elevated: bool) {
        picture_fixture(during_staging, harmless, elevated, None, false, None);
    }

    #[test]
    fn r17_cleanup_preserves_video_rotation() {
        assert_eq!(ROTATION_US, 60_000_000);
    }

    #[test]
    fn r17_video_event_open_slot_without_successor() {
        for fps in [15, 30, 60] {
            picture_fixture(false, false, false, Some(fps), false, None);
        }
    }

    #[test]
    #[ignore = "Windows video owner with synthetic outstanding slots"]
    fn r17_mf_epochs_outstanding_slots() {
        picture_fixture(false, false, false, Some(30), true, None);
    }

    #[test]
    #[ignore = "Windows async hardware H.264 4K30, synthetic video and two MP4 parts"]
    fn r17_mf_epochs_video_recovery() {
        encoder::empty_epochs::with_hardware(|encoder, input| {
            picture_fixture(false, false, false, Some(30), false, Some((encoder, input, false)));
        });
    }

    #[test]
    #[ignore = "Windows hardware rejection before IDR, Microsoft H.264 fallback and two MP4 parts"]
    fn r17_mf_epochs_software_video() {
        encoder::empty_epochs::with_hardware(|encoder, input| {
            picture_fixture(false, false, false, Some(30), false, Some((encoder, input, true)));
        });
    }

    fn picture_fixture(during_staging: bool, harmless: bool, elevated: bool, open_fps: Option<u32>, interrupted: bool,
        hardware: Option<(encoder::Encoder, encode::Input, bool)>) {
        use super::super::encode::EncodeOwner;
        use crate::capture::frame::{CaptureColor, FrameExtent, MonitorGeometry};
        use crate::protocol::{CaptureEpoch, FrameId, GeometryEpoch, GeometryId, PhysicalRect};
        let id = MonitorId(1);
        let directory = hardware.as_ref().map(|_| frames::packet_contract_tests::Directory::new("recovery"));
        let root = directory.as_ref().map(|d| d.0.clone())
            .unwrap_or_else(|| std::env::temp_dir().join("screen-fix-display-gap-owner"));
        let worker = WorkerSession::still_fixture(root.clone());
        let layout = AttemptLayout::still_fixture(root);
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) };
        worker.connect_fixture_pipeline(Arc::new(super::super::pipeline::Pipeline::new([id].into_iter())));
        let mut prefix = worker.pipeline_notify().connect_video_prefix(id).unwrap();
        let close_at = |time| worker.fixture_boundary(Receipt { clock, qpc: QpcTick(time),
            boundary: AdmissionBoundary { time: SessionTimeUs(time), qpc: QpcTick(time), ..opening }, tick_anchor: None }, true);
        if open_fps.is_some() {
            worker.fixture_boundary(Receipt { clock, qpc: opening.qpc, boundary: opening, tick_anchor: None }, false);
        } else {
            close_at(66_666);
        }
        let policy = FramePolicy::default();
        let foreground = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 } };
        let publish_visit = |grant| {
            let visit = crate::protocol::ipc::elevated::VisitBinding {
                epoch: opening.epoch, source_generation: NonZeroU64::MIN,
                grant: NonZeroU64::new(grant).unwrap(), witness_revision: 0, foreground: foreground.into(),
                focus_generation: crate::protocol::FocusGeneration(1), focus_revision: 0, resync_revision: NonZeroU64::MIN,
            };
            policy.publish_elevated(visit, QpcTick(0), QpcTick(1), SessionTimeUs(1), opening, clock);
            policy.current(opening.epoch, SessionTimeUs(1)).unwrap().generation
        };
        let generation = if elevated { Some(publish_visit(1)) } else {
            policy.publish(Some(foreground), SessionTimeUs(0), opening, false);
            None
        };
        let [width, height] = hardware.as_ref().map_or([2, 2], |(encoder, _, _)| encoder.format.source);
        let size = [width as i32, height as i32];
        let geometry = MonitorGeometry { id: GeometryId { monitor: id, epoch: GeometryEpoch(1) },
            bounds: PhysicalRect::new(0, 0, size[0], size[1]).unwrap(), dpi_x: None, dpi_y: None };
        let (geometry_updates, updates) = channel::channel_with_capacity(Default::default(), 1);
        geometry_updates.send(Some(geometry));
        let mut capture_geometry = CaptureGeometry { updates, current: None };
        let metadata = FrameMetadata { capture_source: if elevated { crate::package::metadata::SelectedSourceKind::Elevated } else { crate::package::metadata::SelectedSourceKind::Ordinary }, id: FrameId { monitor: id, epoch: CaptureEpoch(1), sequence: crate::protocol::FrameSequence(1) },
            geometry, admission: opening.epoch, approval_generation: generation,
            source_t_us: SessionTimeUs(0), recv_t_us: SessionTimeUs(0), source_uncertainty_us: None,
            color: CaptureColor::Sdr, extent: FrameExtent::new(width, height).unwrap() };
        let previous = Observation { withdrawn: false, input: encode::Input::Memory(Arc::from(vec![0_u8;6])), metadata, available: SessionTimeUs(0), change: None };
        let (frames, mut resolved) = Frames::fixture(id);
        let lane = frames.lane(id).map_err(|error| error.to_error(FailureComponent::Video)).unwrap();
        let wake = worker.pipeline_notify().video_wake(id).unwrap();
        let (_send, mut receive) = channel::channel(wake.clone());
        let (_change, mut changes) = channel::channel(Default::default());
        let (probe, mut _probes) = channel::channel(Default::default());
        let loss = VideoLoss { worker: &worker, id, probes: &probe, reports: None };
        let fps = open_fps.unwrap_or(30);
        let capacity = capacity_for(fps);
        let evidence = slots::Evidence::new(capacity.staged_slots);
        let timeline = slots::Timeline::new(SessionTimeUs(0), fps).map_err(|error| error.to_error(FailureComponent::Video)).unwrap();
        let prior_slot = timeline.slot(0).map_err(|error| error.to_error(FailureComponent::Video)).unwrap();
        let prior = slots::Row::pending(id, opening.epoch, prior_slot, SessionTimeUs(0), SessionTimeUs(0),
            Some(slots::Source { metadata: &previous.metadata, change: None, repeated: false }), None);
        let mut publication = Publication::default();
        publication.staging_bound = capacity.staged_slots;
        publication.begin_epoch(0, opening, &lane.mark);
        publication.staged.insert(0, prior.clone());
        let mut progress = Progress { next: 1, ..Progress::default() };
        let mut summary: MonitorVideo = serde_json::from_value(serde_json::json!({"monitor":1,"fps":fps,"degraded":false,
            "slots":0,"encoded":0,"approval_suppressed":0,"unavailable":false,"segments":[]})).unwrap();
        let geometry_video = Geometry { display_id:"fixture".into(), desktop_rect:[0,0,size[0],size[1]],source_size:size,video_size:[width,height],content_rect:None,video_scale:None };
        let (withdraw, withdrawal_input) = channel::channel(Default::default());
        let mut withdrawals = VideoWithdrawals::new(withdrawal_input);
        let (finish, _receiver) = super::super::mp4::handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
        let finish = finish.bind().unwrap_or_else(|e| panic!("{e}"));
        let mut updates = policy.connect_media(Default::default());
        let mut power = worker.power().monitor(id, true).unwrap();
        let initial = power.receive();
        let mut state = Video { fixture_now: None, fixture_replay: None, fixture_software: None, power: &mut power, policy: &mut updates, input_prefix: &mut prefix, finish: &finish, id, worker: &worker, layout: &layout, frames: &frames, lane,
            capture_geometry: &mut capture_geometry, changes: &mut changes, change: None, change_ready: false, marks: &mut slots::CaptureMarks { receive: channel::channel(Default::default()).1, future: None }, evidence: &evidence, loss,
            timeline, opening, cutoff: None, selection: Selection { receive: &mut receive, wake: &wake, future: None, candidate: None, previous: Some(previous), missing: false },
            outstanding: VecDeque::from([RecordedSlot { slot: prior.slot, pts: 0, duration: prior_slot.duration(None).map_err(|error| error.to_error(FailureComponent::Video)).unwrap(), forced: true }]),
            headers: h264::Headers::default(), current: None, force_pending: true, summary: &mut summary,
            publication: &mut publication, progress: &mut progress, clock,
            preserve_rotation_part: true, approval_break: false,
            withdrawals: &mut withdrawals, elevated, geometry: geometry_video, encoding: None, rejected_encoders: Vec::new(),
            capacity, suspends: SuspendWatch::new(initial) };
        if let Some((active, input, fallback)) = hardware {
            // Capture and live correction have separate ID sequences (R12).
            let first = next_capture_segment(0).unwrap();
            let resumed = next_capture_segment(first.0).unwrap();
            let path = layout.path(ArtifactKind::VideoSegment { monitor: id, segment: first });
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            state.selection.previous.as_mut().unwrap().input = input;
            state.encoding = Some(active.encoding());
            state.geometry = video_geometry(state.geometry.clone(), active.format);
            state.outstanding.clear();
            state.publication.staged.clear();
            state.progress.next = 0;
            state.force_pending = false;
            state.preserve_rotation_part = false;
            state.fixture_now = Some(prior_slot.end);
            state.fixture_replay = Some((6, 14));
            if fallback { state.fixture_software = Some(_send.clone()); }
            let mut active = Some(active);
            let mut history = crate::package::metadata::EncoderNegotiation::default();
            state.run_encoder(&mut active, &mut history).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(history.attempts.iter().filter(|a| !a.attempt.software).count(), 1);
            assert_eq!(active.as_ref().unwrap().software(), fallback);
            assert_eq!(state.summary.degraded, fallback);
            assert_eq!(state.summary.fps, if fallback { 15 } else { 30 });
            if fallback {
                assert!(matches!(_probes.try_recv(), Ok(encoder::Probe::InstallSoftware(mode)) if mode.software && mode.format.fps == 15));
                assert!(history.attempts.last().is_some_and(|a| a.attempt.software && a.attempt.qualified));
            }
            assert_eq!(state.progress.recovery, Recovery::Normal);
            assert!(!state.summary.unavailable && !probe.is_closed());
            assert_eq!(state.progress.segment_number, resumed.0);
            state.close_open_segment(slots::Missing::EncoderSkipped).unwrap_or_else(|e| panic!("{e}"));
            assert!(!state.summary.unavailable);
            let mut receiver = _receiver;
            for _ in 0..2 {
                receiver.service(|| None, #[cfg(feature = "dev-log")] None, #[cfg(feature = "dev-log")] 0);
            }
            let rows = frames::packet_contract_tests::publish_recovery(resolved);
            assert_eq!(rows.len(), 14);
            let resumed_slot = if fallback { 9 } else { 7 };
            let at = timeline.slot(8).unwrap_or_else(|e| panic!("{e}")).start;
            let software_grid = slots::Timeline::new(at, 15).unwrap_or_else(|e| panic!("{e}")).with_first(8);
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row.slot, i as u64);
                let grid = if fallback && i >= 8 { software_grid } else { timeline };
                assert_eq!(row.pts_us, grid.slot(row.slot).unwrap_or_else(|e| panic!("{e}")).start);
                if (6..resumed_slot).contains(&row.slot) { assert_eq!(row.reason, Some(slots::Missing::EncoderUnavailable)); }
                if row.slot >= resumed_slot { assert_eq!(row.segment, Some(resumed)); }
            }
            assert_eq!(rows[0].segment, Some(first));
            active.unwrap().finish().unwrap_or_else(|e| panic!("{e}"));
            eprintln!("MF_VIDEO_RECOVERY parts=2 slots={} software={fallback} resumed={resumed_slot}", rows.len());
            return;
        }
        if open_fps.is_some() {
            let slot = timeline.slot(1).unwrap_or_else(|e| panic!("{e}"));
            let second = timeline.slot(2).unwrap_or_else(|e| panic!("{e}"));
            let mut frame = state.selection.previous.clone().unwrap();
            let newest = SessionTimeUs(slot.end.0 - 3);
            for (seq, at) in [(2, slot.start), (3, newest)] {
                frame.metadata.id.sequence = crate::protocol::FrameSequence(seq);
                frame.metadata.source_t_us = at;
                frame.metadata.recv_t_us = at;
                frame.available = SessionTimeUs(at.0 + 1);
                _send.send(frame.clone());
            }
            state.fixture_now = Some(SessionTimeUs(slot.end.0 - 1));
            assert!(matches!(state.next_frame(), Ok(encode::Next::Wait(Some(_)))));
            assert_eq!(state.progress.next, 1);
            state.fixture_now = Some(slot.end);
            let encode::Next::Frame(picture) = state.next_frame().unwrap_or_else(|e| panic!("{e}"))
                else { panic!("slot waited for a future frame at {fps} fps") };
            assert_eq!(picture.pts, slot.pts().unwrap_or_else(|e| panic!("{e}")));
            let row = &state.publication.staged[&1];
            assert_eq!(row.source_t_us, Some(newest));
            assert_eq!(row.repeated, Some(false));
            assert_eq!(row.slot_decided_t_us, slot.end);
            assert!(state.selection.future.is_none());

            if interrupted {
                // Slot 0 has no output yet. Slot 1 was staged before the failed
                // ProcessInput. Neither has a sample in a segment.
                let failure = unavailable("Injected MFT failure").with_kind(ProbeKind::EncoderStream);
                assert_eq!(state.recovery_for(&failure, false), None);
                state.preserve_rotation_part = false;
                assert_eq!(state.recovery_for(&failure, true), None);
                assert_eq!(state.recovery_for(&unavailable("MP4 failure"), false), None);
                assert_eq!(state.recovery_for(&failure, false), Some(Recovery::Reactivate));
                assert_eq!(state.outstanding.len(), 2);
                state.interrupt_encoder(&failure, Recovery::Reactivate).unwrap_or_else(|e| panic!("{e}"));
                state.progress.recovery = Recovery::AwaitIdr;
                assert_eq!(state.recovery_for(&failure, false), Some(Recovery::Software));
                assert_eq!(state.recovery_for(&failure, true), None);
                assert!(state.outstanding.is_empty() && state.publication.staged.is_empty());
                assert!(!state.summary.unavailable && !probe.is_closed());
                let mut rows = Vec::new();
                while let Ok(packet) = resolved.try_recv() { rows.extend(packet.rows); }
                assert_eq!(rows.len(), 2);
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row.slot, i as u64);
                    assert!(!row.encoded);
                    assert_eq!(row.reason, Some(slots::Missing::EncoderUnavailable));
                }
                state.fixture_now = Some(second.end);
                let encode::Next::Frame(next) = state.next_frame().unwrap_or_else(|e| panic!("{e}"))
                    else { panic!("missing first picture after interruption") };
                assert!(next.force_idr);
                assert_eq!(next.pts, second.pts().unwrap_or_else(|e| panic!("{e}")));
                assert_eq!(state.outstanding.len(), 1);
                assert_eq!(state.outstanding[0].slot, 2);
                assert_eq!(state.publication.published_through, 2);
                // Close before activation, including the last partial slot.
                state.skip_outstanding(slots::Missing::EncoderUnavailable).unwrap_or_else(|e| panic!("{e}"));
                state.progress.recovery = Recovery::Reactivate;
                close_at(second.end.0 + 1);
                assert!(state.recovery_boundary().unwrap_or_else(|e| panic!("{e}")));
                assert_eq!(state.progress.next, 4);
                assert_eq!(state.publication.published_through, 4);
                assert_eq!(state.progress.recovery, Recovery::Reactivate);
                return;
            }

            // A conversion from the closed slot arrives after its decision.
            frame.metadata.id.sequence = crate::protocol::FrameSequence(4);
            frame.metadata.source_t_us = SessionTimeUs(slot.end.0 - 1);
            frame.metadata.recv_t_us = frame.metadata.source_t_us;
            frame.available = SessionTimeUs(slot.end.0 + 1);
            _send.send(frame);
            state.fixture_now = Some(second.end);
            let encode::Next::Frame(repeat) = state.next_frame().unwrap_or_else(|e| panic!("{e}"))
                else { panic!("empty slot waited for a successor at {fps} fps") };
            assert_eq!(repeat.pts, second.pts().unwrap_or_else(|e| panic!("{e}")));
            let row = &state.publication.staged[&2];
            assert_eq!(row.repeated, Some(true));
            assert_eq!(row.source_t_us, Some(newest));
            assert_eq!(row.slot_decided_t_us, second.end);
            assert_eq!(state.summary.counters.arrived_after_decision, 1);
            eprintln!("PERF_LAST phase=video_event_slot scope=synthetic fps={fps} fresh=1 repeated=1 late=1 added_us={}",
                row.slot_decided_t_us.0 - second.end.0);
            return;
        }
        if harmless {
            if elevated { assert_ne!(generation, Some(publish_visit(2))); }
            else { policy.observe_foreground_proof(Some(foreground), 1); }
            assert!(matches!(state.next_frame(), Ok(encode::Next::Frame(_))));
            assert_eq!(state.outstanding.len(), 2);
            assert_eq!(state.publication.staged[&state.outstanding.back().unwrap().slot].source_t_us, Some(SessionTimeUs(0)));
            return;
        }
        let mut fresh = state.selection.previous.clone().unwrap();
        policy.foreground_unavailable_at(Some(SessionTimeUs(35_000)));
        assert!(matches!(state.next_frame().map_err(|error| error.to_error(FailureComponent::Video)).unwrap(), encode::Next::DrainPrefix));
        state.prefix_drained().map_err(|error| error.to_error(FailureComponent::Video)).unwrap();
        assert!(state.outstanding.is_empty());
        assert!(!state.force_pending && !state.preserve_rotation_part && !state.approval_break);
        assert!(matches!(state.next_frame().map_err(|error| error.to_error(FailureComponent::Video)).unwrap(), encode::Next::Advance));
        let mut rows = Vec::new();
        while let Ok(packet) = resolved.try_recv() { rows.extend(packet.rows); }
        let mut rows = rows.into_iter();
        let skipped = rows.next().unwrap();
        assert_eq!(skipped.reason, Some(slots::Missing::EncoderSkipped));
        let gap = rows.next().unwrap();
        assert_eq!(gap.reason, Some(slots::Missing::ApprovalSuppressed));
        assert!(!gap.encoded && gap.frame_id.is_none());
        assert!(state.selection.previous.is_none());
        close_at(100_000);
        policy.publish(Some(foreground), SessionTimeUs(65_000), opening, false);
        assert!(matches!(state.next_frame().unwrap_or_else(|e| panic!("{e}")), encode::Next::Advance));
        let empty = resolved.try_recv().unwrap();
        assert_eq!(empty.rows[0].reason, Some(slots::Missing::BeforeFirstFrame));
        assert!(empty.rows[0].frame_id.is_none());
        let slot = timeline.slot(3).unwrap_or_else(|e| panic!("{e}"));
        close_at(slot.end.0);
        let at = SessionTimeUs(slot.start.0 + 1);
        fresh.metadata.id.sequence = crate::protocol::FrameSequence(2);
        fresh.metadata.source_t_us = at;
        fresh.metadata.recv_t_us = at;
        fresh.available = SessionTimeUs(at.0 + 1);
        if during_staging {
            state.selection.previous = Some(fresh);
            let frame = &state.selection.previous.as_ref().unwrap().metadata;
            let row = slots::Row::pending(id, opening.epoch, slot, slot.end, slot.end,
                Some(slots::Source { metadata: frame, change: None, repeated: false }), None);
            withdraw.send(Withdrawal { id: frame.id, captured: frame.source_t_us });
            let encode::Next::Frame(picture) = state.submit_slot(row, slot, None).unwrap_or_else(|e| panic!("{e}"))
                else { panic!("expected retained encoder input") };
            state.withdrawals.active.expire(SessionTimeUs(at.0 + 1));
            assert!(state.withdraw_pending(picture.pts).unwrap_or_else(|e| panic!("{e}")));
            assert!(state.outstanding.is_empty());
            assert_eq!(resolved.try_recv().unwrap().rows[0].reason, Some(slots::Missing::ApprovalSuppressed));
            return;
        }
        _send.send(fresh);
        let encode::Next::Frame(picture) = state.next_frame().map_err(|error| error.to_error(FailureComponent::Video)).unwrap() else { panic!("fresh picture must resume") };
        assert!(picture.force_idr, "the new permitted run must start independently");
        assert_eq!(state.outstanding.len(), 1);
        let resumed = &state.publication.staged[&state.outstanding.front().unwrap().slot];
        assert_eq!(resumed.source_t_us, Some(at));
        assert_eq!(resumed.repeated, Some(false));
        assert!(!state.withdraw_pending(picture.pts).unwrap_or_else(|e| panic!("{e}")));
        let source = state.publication.staged[&state.outstanding.back().unwrap().slot].frame_id.unwrap();
        withdraw.send(Withdrawal { id: crate::protocol::FrameId { sequence: crate::protocol::FrameSequence(source.sequence.0 + 1), ..source },
            captured: at });
        assert!(!state.withdraw_pending(picture.pts).unwrap_or_else(|e| panic!("{e}")));
        assert!(!state.approval_break, "an unrelated withdrawal must preserve the open prefix");
        withdraw.send(Withdrawal { id: source, captured: at });
        state.receive_withdrawals().unwrap_or_else(|e| panic!("{e}"));
        state.withdrawals.active.expire(SessionTimeUs(at.0 + 1));
        assert!(state.selection.previous.as_ref().unwrap().withdrawn);
        assert!(state.withdraw_pending(picture.pts).unwrap_or_else(|e| panic!("{e}")));
        assert!(state.approval_break && !state.force_pending && state.outstanding.is_empty());
        let lost = resolved.try_recv().expect("withdrawn picture");
        assert_eq!(lost.rows.len(), 1);
        assert_eq!(lost.rows[0].reason, Some(slots::Missing::ApprovalSuppressed));
        assert!(lost.rows[0].frame_id.is_none());
        state.publication.last_receipt = Some(SessionTimeUs(90));
        assert_eq!(state.receipt(SessionTimeUs(100), Some(SessionTimeUs(80))), SessionTimeUs(90));

    }
    #[test]
    fn ordinary_last_video_slot_retains_policy_at_pause_and_stop() {
        for stopping in [false, true] {
            let worker = WorkerSession::still_fixture(std::env::temp_dir().join("screen-fix-video-closing-policy"));
            let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) };
            let receipt = Receipt { clock: ClockOrigin { origin_qpc: QpcTick(0),
                qpc_frequency: QpcFrequency(NonZeroU64::MIN) }, qpc: QpcTick(0), boundary: opening, tick_anchor: None };
            worker.fixture_boundary(receipt, false);
            let policy = FramePolicy::default();
            let foreground = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
                process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 } };
            policy.publish_for_source(Some(foreground), SessionTimeUs(100), opening, false,
                policy.event_revision(), worker.active_source(opening.epoch));
            let closed = Receipt { boundary: AdmissionBoundary { time: SessionTimeUs(150), ..opening }, ..receipt };
            if stopping { worker.fixture_stop(closed); } else { worker.fixture_boundary(closed, true); }
            // Exactly the production next_frame approval decision for the final
            // clipped slot. No new Context observation can refresh the policy.
            policy.publish_for_source(None, SessionTimeUs(160), opening, false,
                policy.event_revision(), worker.active_source(opening.epoch));
            let decision = SlotDecision { slot: slots::Slot { index: 0, start: SessionTimeUs(100), end: SessionTimeUs(200) },
                at: SessionTimeUs(150), end: SessionTimeUs(150), cutoff: Some(SessionTimeUs(150)) };
            assert!(policy.video_source(opening.epoch, decision.slot.start, decision.end).is_some());
            let later = SlotDecision { at: SessionTimeUs(50_101), ..decision };
            assert!(policy.video_source(opening.epoch, later.slot.start, later.end).is_some(), "silence does not expire ordinary admission");
            policy.clear();
            assert!(policy.video_source(opening.epoch, decision.slot.start, decision.end).is_none(), "real invalidation still wins");
        }
    }
}
