//! Feature-only CPU-side timing. Fence observations bound completion; they are
//! not GPU timestamp queries and must never be labelled GPU execution time.
use std::{cell::{Cell, RefCell}, rc::Rc, time::{Duration, Instant}};
use crate::devlog::devlog;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Stage {
    CaptureStills, CaptureReadbacks, CaptureThumbnails, CaptureDeliver,
    CaptureStaged, CapturePrepare, CaptureDequeue, CaptureApproval, CaptureTake,
    CaptureIteration, AcquireOutput, CreateViews, BlitCall, SignalFlush,
    SubmitCall, FencePollGap, FenceNotReadyUntil, FenceReadyObserved,
    ReadyToDeliver, EncoderInput, SendInput, ApprovalDeferred,
    BusyGpuPending, BusyReadyUncollected, BusyProbeError, SoftwareInputLimit, Nv12TextureLimit,
    CapturePark, CaptureCopy, CapturePublicationApproval, CapturePublish, NoOutputResource, CaptureApprovalWait,
    VideoNext, VideoPermission, VideoClose, VideoVerdict, VideoRegister, MftOutput, MftInput, CodecPark, PngCorrection, PngAttempt, PngPermission, PngHash, PngWrite, PngSync, PngProvenance, PngPark, HistoryLookup, HistorySync, HistoryIngest, HistoryProve, HistoryAdopt, HistoryMutex, HistoryBusy, VideoLate, VideoPressureEvidence, VideoQueueEvidence, VideoConversionEvidence, PngPendingPermission, PngPendingRate, PngSaved, PngReused, PngDropped, PngFailed, PngQueueAge, PngSourceAge, PngQueued, PngBlockedPermission, PngBlockedRate, PngReady, WaitHistory, WaitEpoch, WaitTime, BundleCorrection, RepairPark, HistoryIndex, HistoryFootprint, HistoryPublish, PngRows,
}
const N: usize = Stage::PngRows as usize + 1;
const NAMES: [&str; N] = [
    "capture_stills", "capture_readbacks", "capture_thumbnails", "capture_deliver",
    "capture_staged", "capture_prepare", "capture_dequeue", "capture_approval", "capture_take",
    "capture_iteration", "acquire_output", "create_views", "blit_call", "signal_flush",
    "submit_call", "fence_poll_gap", "fence_not_ready_until", "fence_ready_observed",
    "ready_to_deliver", "encoder_input", "send_input", "approval_deferred",
    "busy_gpu_pending", "busy_ready_uncollected", "busy_probe_error", "software_input_limit", "nv12_texture_limit",
    "capture_park", "capture_copy", "capture_publication_approval", "capture_publish", "no_output_resource", "capture_approval_wait",
    "video_next", "video_permission", "video_close", "video_verdict", "video_register", "mft_output", "mft_input", "codec_park", "png_correction", "png_attempt", "png_permission", "png_hash", "png_write", "png_sync", "png_provenance", "png_park", "history_lookup", "history_sync", "history_ingest", "history_prove", "history_adopt", "history_mutex", "history_busy", "video_late", "video_pressure_evidence", "video_queue_evidence", "video_conversion_evidence", "png_pending_permission", "png_pending_rate", "png_saved", "png_reused", "png_dropped", "png_failed", "png_queue_age", "png_source_age", "png_queued", "png_blocked_permission", "png_blocked_rate", "png_ready", "wait_history", "wait_epoch", "wait_time", "bundle_correction", "repair_park", "history_index", "history_footprint", "history_publish", "png_rows",
];
#[derive(Clone, Copy, Default)]
struct Metric { count: u64, total_us: u128, max_us: u128, max_id: [u64; 3], outcomes: [u64; 4] }
impl Metric {
    fn add(&mut self, us: u128) {
        self.count += 1;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
    }
}

pub(super) struct Timings {
    tag: &'static str,
    since: Cell<Instant>,
    metrics: RefCell<[Metric; N]>,
}
impl Timings {
    pub fn new(tag: &'static str) -> Rc<Self> {
        Rc::new(Self { tag, since: Cell::new(Instant::now()), metrics: RefCell::new([Metric::default(); N]) })
    }
    pub fn record(&self, stage: Stage, elapsed: Duration) {
        let mut metrics = self.metrics.borrow_mut();
        let metric = &mut metrics[stage as usize]; metric.add(elapsed.as_micros()); metric.outcomes[0] += 1;
    }
    pub fn maybe_flush(&self) {
        if self.since.get().elapsed() >= Duration::from_secs(1) { self.flush(); }
    }
    pub fn span(self: &Rc<Self>, stage: Stage) -> Span {
        Span { timings: self.clone(), stage, start: Instant::now(), id: [0; 3], outcome: 0 }
    }
    pub fn flush(&self) {
        let values = self.metrics.replace([Metric::default(); N]);
        let elapsed = self.since.replace(Instant::now()).elapsed().as_micros();
        // One bounded line per owner/window; stages are inclusive, not additive.
        use std::fmt::Write as _;
        let mut line = String::new();
        for (name, value) in NAMES.iter().zip(values) {
            if value.count != 0 {
                let _ = write!(line, " {name}={}/{}/{}@{},{},{}:{},{},{},{}",
                    value.count, value.total_us, value.max_us, value.max_id[0], value.max_id[1], value.max_id[2],
                    value.outcomes[0], value.outcomes[1], value.outcomes[2], value.outcomes[3]);
            }
        }
        if !line.is_empty() { devlog!(self.tag, "window_us={elapsed} format=n/total_us/max_us@monitor,epoch,item:plain,ok,error,unwind{line}"); }
    }
}
impl Drop for Timings { fn drop(&mut self) { self.flush(); } }
pub(super) struct Span { timings: Rc<Timings>, stage: Stage, start: Instant, id: [u64; 3], outcome: usize }
impl Span { pub fn outcome(&mut self, value: usize) { self.outcome = value; } }
impl Drop for Span {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed().as_micros();
        {
            let mut metrics = self.timings.metrics.borrow_mut();
            let metric = &mut metrics[self.stage as usize];
            if metric.count == 0 || elapsed > metric.max_us { metric.max_id = self.id; }
            metric.add(elapsed);
            metric.outcomes[if std::thread::panicking() { 3 } else { self.outcome }] += 1;
        }
        if matches!(self.stage, Stage::CaptureIteration) { self.timings.maybe_flush(); }
    }
}

pub(super) struct SampleTiming {
    pub submitted: Instant,
    last_check: Cell<Instant>,
    last_not_ready: Cell<Option<Instant>>,
    first_ready: Cell<Option<Instant>>,
}
impl SampleTiming {
    pub fn new() -> Self {
        let now = Instant::now();
        Self { submitted: now, last_check: Cell::new(now), last_not_ready: Cell::new(None), first_ready: Cell::new(None) }
    }
    pub fn observe(&self, ready: bool, at: Instant, timings: &Timings) {
        let last = self.last_check.replace(at);
        timings.record(Stage::FencePollGap, at.saturating_duration_since(last));
        if ready {
            if self.first_ready.get().is_none() {
                self.first_ready.set(Some(at));
                timings.record(Stage::FenceReadyObserved, at.saturating_duration_since(self.submitted));
                // No failed probe means the lower bound is zero, not an
                // assertion that the GPU completed immediately after Flush.
                timings.record(Stage::FenceNotReadyUntil,
                    self.last_not_ready.get().map_or(Duration::ZERO, |t| t.saturating_duration_since(self.submitted)));
            }
        } else { self.last_not_ready.set(Some(at)); }
    }
    pub fn ready_age(&self) -> Duration {
        self.first_ready.get().map_or(Duration::ZERO, |at| at.elapsed())
    }
    pub fn detail(&self) -> String {
        format!("since_submit_us={} since_probe_us={} ready_observed={} ready_age_us={}",
            self.submitted.elapsed().as_micros(), self.last_check.get().elapsed().as_micros(),
            self.first_ready.get().is_some(), self.ready_age().as_micros())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conversion_timing_keeps_all_samples_and_flushes_tail() {
        let log = crate::devlog::capture_fixture(|| {
            let stats = Timings::new("video_timing_test");
            stats.record(Stage::BusyReadyUncollected, Duration::ZERO);
            stats.record(Stage::BlitCall, Duration::from_micros(10));
            stats.record(Stage::BlitCall, Duration::from_micros(90));
        });
        assert!(log.contains("blit_call=2/100/90"));
        assert!(log.contains("busy_ready_uncollected=1/"));
    }
    #[test]
    fn timed_result_preserves_error_and_flushes_on_early_exit() {
        let log = crate::devlog::capture_fixture(|| {
            let _session = OwnerSession::start();
            let result: Result<(), &str> = crate::platform::windows::trace_result!(HistoryIngest, [0, 7, 42], {
                Err("injected")?;
                Ok(())
            });
            assert_eq!(result, Err("injected"));
        });
        assert!(log.contains("history_ingest=1/"));
        assert!(log.contains("@0,7,42:0,0,1,0"));
    }
    #[test]
    fn scope_records_unwind_and_keeps_maximum_identity() {
        let stats = Timings::new("video_timing_test");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut span = stats.span(Stage::PngAttempt);
            span.id = [0, 1, 23];
            panic!("diagnostic unwind");
        }));
        let metrics = stats.metrics.borrow();
        let metric = metrics[Stage::PngAttempt as usize];
        assert_eq!(metric.count, 1);
        assert_eq!(metric.outcomes, [0, 0, 0, 1]);
        assert_eq!(metric.max_id, [0, 1, 23]);
    }
    #[test]
    fn completion_observation_is_separate_from_delivery_delay() {
        let stats = Timings::new("video_timing_test");
        let sample = SampleTiming::new();
        sample.observe(false, sample.submitted + Duration::from_millis(2), &stats);
        sample.observe(true, sample.submitted + Duration::from_millis(8), &stats);
        sample.observe(true, sample.submitted + Duration::from_millis(9), &stats);
        let values = stats.metrics.borrow();
        assert_eq!(values[Stage::FenceNotReadyUntil as usize].max_us, 2_000);
        assert_eq!(values[Stage::FenceReadyObserved as usize].max_us, 8_000);
        assert_eq!(values[Stage::FenceReadyObserved as usize].count, 1);
        assert_eq!(values[Stage::FencePollGap as usize].max_us, 6_000);
    }
}

// Guards record only; writing happens at lock-free owner loop boundaries.
thread_local! { static OWNER: Rc<Timings> = Timings::new("owner_timing"); }
pub(super) fn owner_span(stage: Stage, id: [u64; 3]) -> Span {
    OWNER.with(|timings| { let mut span = timings.span(stage); span.id = id; span })
}
pub(super) fn owner_record(stage: Stage, elapsed: Duration, id: [u64; 3]) {
    OWNER.with(|timings| {
        let mut metrics = timings.metrics.borrow_mut(); let metric = &mut metrics[stage as usize];
        if metric.count == 0 || elapsed.as_micros() > metric.max_us { metric.max_id = id; }
        metric.add(elapsed.as_micros()); metric.outcomes[0] += 1;
    });
}
pub(super) fn owner_poll() { OWNER.with(|timings| timings.maybe_flush()); }
pub(super) struct OwnerSession;
impl OwnerSession {
    pub fn start() -> Self { OWNER.with(|timings| timings.flush()); Self }
}
impl Drop for OwnerSession { fn drop(&mut self) { OWNER.with(|timings| timings.flush()); } }

pub(super) fn observe_wait(wait: super::live_repair::WaitFor, id: [u64; 3]) {
    if wait.history { owner_record(Stage::WaitHistory, Duration::ZERO, id); }
    if wait.epoch_registration { owner_record(Stage::WaitEpoch, Duration::ZERO, id); }
    if wait.fence.is_some() { owner_record(Stage::WaitTime, Duration::ZERO, id); }
}
