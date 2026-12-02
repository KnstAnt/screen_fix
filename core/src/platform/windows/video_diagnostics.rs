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
}
const N: usize = Stage::CaptureApprovalWait as usize + 1;
const NAMES: [&str; N] = [
    "capture_stills", "capture_readbacks", "capture_thumbnails", "capture_deliver",
    "capture_staged", "capture_prepare", "capture_dequeue", "capture_approval", "capture_take",
    "capture_iteration", "acquire_output", "create_views", "blit_call", "signal_flush",
    "submit_call", "fence_poll_gap", "fence_not_ready_until", "fence_ready_observed",
    "ready_to_deliver", "encoder_input", "send_input", "approval_deferred",
    "busy_gpu_pending", "busy_ready_uncollected", "busy_probe_error", "software_input_limit", "nv12_texture_limit",
    "capture_park", "capture_copy", "capture_publication_approval", "capture_publish", "no_output_resource", "capture_approval_wait",
];
#[derive(Clone, Copy, Default)]
struct Metric { count: u64, total_us: u128, max_us: u128 }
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
        self.metrics.borrow_mut()[stage as usize].add(elapsed.as_micros());
    }
    pub fn maybe_flush(&self) {
        if self.since.get().elapsed() >= Duration::from_secs(1) { self.flush(); }
    }
    pub fn span(self: &Rc<Self>, stage: Stage) -> Span {
        Span { timings: self.clone(), stage, start: Instant::now() }
    }
    pub fn flush(&self) {
        let values = self.metrics.replace([Metric::default(); N]);
        let elapsed = self.since.replace(Instant::now()).elapsed().as_micros();
        for (name, value) in NAMES.iter().zip(values) {
            if value.count != 0 {
                devlog!(self.tag, "stage={name} count={} total_us={} max_us={} window_us={elapsed}",
                    value.count, value.total_us, value.max_us);
            }
        }
    }
}
impl Drop for Timings { fn drop(&mut self) { self.flush(); } }
pub(super) struct Span { timings: Rc<Timings>, stage: Stage, start: Instant }
impl Drop for Span {
    fn drop(&mut self) {
        self.timings.record(self.stage, self.start.elapsed());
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
        assert!(log.contains("stage=blit_call count=2 total_us=100 max_us=90"));
        assert!(log.contains("stage=busy_ready_uncollected count=1"));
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
