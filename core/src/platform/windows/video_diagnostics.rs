//! Feature-only CPU-side timing. Fence observations bound completion; they are
//! not GPU timestamp queries and must never be labelled GPU execution time.
use std::{cell::{Cell, RefCell}, rc::Rc, time::{Duration, Instant}};
use crate::devlog::devlog;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Stage {
    CaptureReadbacks, CaptureThumbnails, CaptureDeliver,
     CapturePrepare, CaptureDequeue,  CaptureTake,
    CaptureIteration, AcquireOutput, CreateViews, BlitCall, SignalFlush,
    SubmitCall, FencePollGap, FenceNotReadyUntil, FenceReadyObserved,
    ReadyToDeliver, ReadyToInput, RepeatToInput, Nv12Pending, EncoderInput, SendInput,
    BusyGpuPending, BusyReadyUncollected, BusyProbeError, SoftwareInputLimit, Nv12TextureLimit,
    CapturePark, CaptureCopy, CapturePublicationApproval, CapturePublish, NoOutputResource, 
    VideoNext, VideoPermission, VideoClose,
    #[cfg(test)] VideoRegister,
    MftOutput, MftInput, CodecPark, PngCorrection, PngAttempt, PngHash, PngWrite, PngSync, PngProvenance, PngPark, HistoryIngest, VideoLate, VideoConversionEvidence, PngPendingRate, PngSaved, PngReused, PngDropped, PngFailed, PngQueueAge, PngSourceAge, PngQueued, PngBlockedRate, PngReady, WaitEpoch, WaitTime, BundleCorrection, RepairPark, HistoryChange, HistorySnapshot,
    CorrectionEvaluate, PngCorrectionQueueAge, PngCorrectionActive, PngEncode, PngFileIo, PngPublish,
    #[cfg(test)] GpuSignal,
    #[cfg(test)] GpuRegister,
    #[cfg(test)] GpuFlush,
    #[cfg(test)] GpuReady,
    #[cfg(test)] GpuEventWait,
    #[cfg(test)] GpuCallbackDrain,
    #[cfg(test)] GpuSlotRelease,
    #[cfg(test)] GpuMap,
    #[cfg(test)] GpuRows,
    #[cfg(test)] GpuUnmap,
    CorrectionSource, CorrectionResolve, CorrectionPermission, CorrectionRewrite, Mp4Finalize, Mp4Release, Mp4Sync, Mp4Publish,
    #[cfg(test)] PngAfterAdmit,
    #[cfg(test)] PngConvert,
    #[cfg(test)] PngCodec,
    #[cfg(test)] PngRateWait,
    #[cfg(test)] PngRateLate,
    OrderSort, OrderResolve,
}
const N: usize = Stage::OrderResolve as usize + 1;
const NAMES: [&str; N] = [
    "capture_readbacks", "capture_thumbnails", "capture_deliver",
     "capture_prepare", "capture_dequeue",  "capture_take",
    "capture_iteration", "acquire_output", "create_views", "blit_call", "signal_flush",
    "submit_call", "fence_poll_gap", "fence_not_ready_until", "fence_ready_observed",
    "ready_to_deliver", "ready_to_process_input", "repeat_source_age", "nv12_pending", "encoder_input", "send_input",
    "busy_gpu_pending", "busy_ready_uncollected", "busy_probe_error", "software_input_limit", "nv12_texture_limit",
    "capture_park", "capture_copy", "capture_publication_approval", "capture_publish", "no_output_resource", 
    "video_next", "video_permission", "video_close",
    #[cfg(test)] "video_register",
    "mft_output", "mft_input", "codec_park", "png_correction", "png_attempt", "png_hash", "png_write", "png_sync", "png_provenance", "png_park", "history_ingest", "video_late", "video_conversion_evidence", "png_pending_rate", "png_saved", "png_reused", "png_dropped", "png_failed", "png_queue_age", "png_source_age", "png_queued", "png_blocked_rate", "png_ready", "wait_epoch", "wait_time", "bundle_correction", "repair_park", "history_change", "history_snapshot",
    "correction_evaluate", "png_correction_queue_age", "png_correction_active", "png_encode", "png_file_io", "png_publish",
    #[cfg(test)] "gpu_signal",
    #[cfg(test)] "gpu_register",
    #[cfg(test)] "gpu_flush",
    #[cfg(test)] "gpu_ready",
    #[cfg(test)] "gpu_event_wait",
    #[cfg(test)] "gpu_callback_drain",
    #[cfg(test)] "gpu_slot_release",
    #[cfg(test)] "gpu_map",
    #[cfg(test)] "gpu_rows",
    #[cfg(test)] "gpu_unmap",
    "correction_source", "correction_resolve", "correction_permission", "correction_rewrite", "mp4_finalize", "mp4_release", "mp4_sync", "mp4_publish",
    #[cfg(test)] "png_after_admit",
    #[cfg(test)] "png_convert",
    #[cfg(test)] "png_codec",
    #[cfg(test)] "png_rate_wait",
    #[cfg(test)] "png_rate_late",
    "order_sort", "order_resolve",
];
#[derive(Clone, Copy, Default)]
struct Metric { count: u64, total_us: u128, max_us: u128, max_id: [u64; 3], max_begin_us: i128, max_end_us: u128, outcomes: [u64; 4] }
impl Metric {
    fn add(&mut self, us: u128) {
        self.count += 1;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
    }
}

pub(super) struct Timings {
    tag: &'static str,
    origin: Instant,
    origin_unix_us: u128,
    since: Cell<Instant>,
    metrics: RefCell<[Metric; N]>,
}
impl Timings {
    pub fn new(tag: &'static str) -> Rc<Self> {
        Rc::new(Self { tag, origin: Instant::now(), origin_unix_us: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros(), since: Cell::new(Instant::now()), metrics: RefCell::new([Metric::default(); N]) })
    }
    pub fn record(&self, stage: Stage, elapsed: Duration) {
        let mut metrics = self.metrics.borrow_mut();
        let metric = &mut metrics[stage as usize];
        if metric.count == 0 || elapsed.as_micros() > metric.max_us {
            metric.max_end_us = self.origin.elapsed().as_micros();
            metric.max_begin_us = metric.max_end_us as i128 - elapsed.as_micros() as i128;
        }
        metric.add(elapsed.as_micros()); metric.outcomes[0] += 1;
    }
    #[cfg(test)]
    pub fn fixture_count(&self, stage: Stage) -> u64 {
        self.metrics.borrow()[stage as usize].count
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
                let _ = write!(line, " {name}={}/{}/{}@{},{},{}:{},{},{},{}~{},{}",
                    value.count, value.total_us, value.max_us, value.max_id[0], value.max_id[1], value.max_id[2],
                    value.outcomes[0], value.outcomes[1], value.outcomes[2], value.outcomes[3], value.max_begin_us, value.max_end_us);
            }
        }
        if !line.is_empty() { devlog!(self.tag, "window_us={elapsed} origin_unix_us={} format=n/total_us/max_us@monitor,epoch,item:plain,ok,error,unwind~begin_us,end_us{line}", self.origin_unix_us); }
    }
}
impl Drop for Timings { fn drop(&mut self) { self.flush(); } }
pub(super) struct Span { timings: Rc<Timings>, stage: Stage, start: Instant, id: [u64; 3], outcome: usize }
impl Span { pub fn outcome(&mut self, value: usize) { self.outcome = value; } }
impl Drop for Span {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed().as_micros();
        if matches!(self.stage, Stage::OrderSort | Stage::OrderResolve) && self.outcome != 1 {
            let phase = NAMES[self.stage as usize];
            let failure = if std::thread::panicking() { "unwind" } else { "error" };
            devlog!("approval_repair", "action={phase} result={failure} expected_rows={} elapsed_us={elapsed}", self.id[2]);
            #[cfg(test)]
            {
                fixture_order(|m| m.errors += 1);
                let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!(
                    "PERF_LAST phase={phase} expected=success actual={failure} expected_rows={} elapsed_us={elapsed}\n", self.id[2]));
            }
        }
        #[cfg(test)] fixture_sample(self.stage, elapsed);
        {
            let mut metrics = self.timings.metrics.borrow_mut();
            let metric = &mut metrics[self.stage as usize];
            if metric.count == 0 || elapsed > metric.max_us {
                metric.max_id = self.id;
                metric.max_end_us = self.timings.origin.elapsed().as_micros();
                metric.max_begin_us = metric.max_end_us as i128 - elapsed as i128;
            }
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
    pub fn ready_at(&self) -> Instant { self.first_ready.get().expect("conversion ready before readback") }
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
        assert_eq!(metric.max_end_us as i128 - metric.max_begin_us, metric.max_us as i128);
        assert!(metric.max_begin_us >= 0, "a scoped call begins after its owner origin");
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
// Unfinished spans retain the error outcome on every early return. The
// original caller still owns and propagates the actual io::Error.
pub(crate) fn order_span(sort: bool, rows: u64) -> impl FnOnce() {
    let mut span = owner_span(if sort { Stage::OrderSort } else { Stage::OrderResolve }, [0, 0, rows]);
    span.outcome(2);
    move || span.outcome(1)
}
pub(super) fn owner_record(stage: Stage, elapsed: Duration, id: [u64; 3]) {
    owner_record_at(stage, elapsed, id, Instant::now());
}

pub(super) fn owner_record_at(stage: Stage, elapsed: Duration, id: [u64; 3], end: Instant) {
    #[cfg(test)] fixture_sample_at(stage, elapsed.as_micros(), end);
    OWNER.with(|timings| {
        let mut metrics = timings.metrics.borrow_mut(); let metric = &mut metrics[stage as usize];
        if metric.count == 0 || elapsed.as_micros() > metric.max_us {
            metric.max_id = id;
            metric.max_end_us = end.saturating_duration_since(timings.origin).as_micros();
            metric.max_begin_us = metric.max_end_us as i128 - elapsed.as_micros() as i128;
        }
        metric.add(elapsed.as_micros()); metric.outcomes[0] += 1;
    });
}
pub(super) fn owner_poll() { OWNER.with(|timings| timings.maybe_flush()); }
#[cfg(test)]
pub(super) fn fixture_flush() { OWNER.with(|timings| timings.flush()); }
pub(super) struct OwnerSession;
impl OwnerSession {
    pub fn start() -> Self { OWNER.with(|timings| timings.flush()); Self }
}
impl Drop for OwnerSession { fn drop(&mut self) { OWNER.with(|timings| timings.flush()); } }

pub(super) fn observe_wait(wait: super::live_repair::WaitFor, id: [u64; 3]) {
    if wait.epoch_registration { owner_record(Stage::WaitEpoch, Duration::ZERO, id); }
    if wait.fence.is_some() { owner_record(Stage::WaitTime, Duration::ZERO, id); }
}

// Opt-in, thread-local, bounded samples for manual measurement fixtures only.
// Production keeps the original fixed-size aggregate and allocates no samples.
#[cfg(test)]
struct FixtureSamples { large_frames: bool, full_passes: Vec<serde_json::Value>, orders: crate::package::revocation::journal::OrderMetrics, correction: Option<serde_json::Value>, values: Vec<(Option<&'static str>, usize, u128, Instant)>, phase: Option<&'static str> }
#[cfg(test)]
thread_local! { static FIXTURE_SAMPLES: RefCell<Option<FixtureSamples>> = const { RefCell::new(None) }; }
#[cfg(test)]
pub(super) fn fixture_sample(stage: Stage, us: u128) {
    fixture_sample_at(stage, us, Instant::now());
}
#[cfg(test)]
fn fixture_sample_at(stage: Stage, us: u128, end: Instant) {
    FIXTURE_SAMPLES.with(|slot| {
        if let Some(samples) = slot.borrow_mut().as_mut() {
            // Sampling each blocked poll would count the same queue age repeatedly
            // and could exhaust the fixture bound on a 120-second run.
            if samples.large_frames && !matches!(stage,
                Stage::PngAfterAdmit | Stage::PngHash | Stage::PngEncode | Stage::PngConvert | Stage::PngCodec |
                Stage::PngFileIo | Stage::PngSync | Stage::PngPublish | Stage::PngWrite |
                Stage::PngAttempt | Stage::PngPendingRate | Stage::PngRateWait | Stage::PngRateLate
            ) { return; }
            assert!(samples.values.len() < 262_144, "performance fixture sample bound exceeded; do not silently truncate");
            samples.values.push((samples.phase, stage as usize, us, end));
        }
    });
}
#[cfg(test)]
pub(super) fn fixture_begin() { fixture_begin_with_filter(false); }
#[cfg(test)]
pub(super) fn fixture_large_frames() -> bool {
    FIXTURE_SAMPLES.with(|slot| slot.borrow().as_ref().is_some_and(|samples| samples.large_frames))
}
#[cfg(test)]
pub(super) fn fixture_begin_with_filter(large_frames: bool) {
    FIXTURE_SAMPLES.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(FixtureSamples { large_frames, full_passes: Vec::new(), orders: Default::default(), correction: None, values: Vec::new(), phase: None });
    });
}
#[cfg(test)]
pub(crate) fn fixture_order(update: impl FnOnce(&mut crate::package::revocation::journal::OrderMetrics)) {
    FIXTURE_SAMPLES.with(|slot| {
        if let Some(samples) = slot.borrow_mut().as_mut() { update(&mut samples.orders); }
    });
}
#[cfg(test)]
pub(super) fn fixture_full_pass(record: impl FnOnce() -> serde_json::Value) {
    FIXTURE_SAMPLES.with(|slot| {
        if let Some(samples) = slot.borrow_mut().as_mut() {
            assert!(samples.full_passes.len() < 262_144, "full correction sample bound exceeded");
            samples.full_passes.push(record());
        }
    });
}
#[cfg(test)]
pub(super) fn fixture_correction(metrics: &impl serde::Serialize) {
    FIXTURE_SAMPLES.with(|slot| {
        if let Some(samples) = slot.borrow_mut().as_mut() {
            samples.correction = Some(serde_json::to_value(metrics).expect("numeric correction metrics"));
        }
    });
}
#[cfg(test)]
pub(super) fn fixture_phase(phase: &'static str) {
    FIXTURE_SAMPLES.with(|slot| slot.borrow_mut().as_mut().expect("fixture_begin").phase = Some(phase));
}
#[cfg(test)]
pub(super) fn fixture_intervals(stage: Stage) -> Vec<(Instant, Instant)> {
    FIXTURE_SAMPLES.with(|slot| slot.borrow().as_ref().expect("fixture_begin").values.iter()
        .filter(|(_, index, _, _)| *index == stage as usize)
        .map(|(_, _, us, end)| (*end - Duration::from_micros(u64::try_from(*us).expect("bounded fixture duration")), *end)).collect())
}
#[cfg(test)]
pub(super) fn fixture_end(case: &str, size: usize, repeat: usize) -> Vec<(&'static str, usize)> {
    let samples = FIXTURE_SAMPLES.with(|slot| slot.borrow_mut().take().expect("fixture_begin"));
    if matches!(case, "history" | "joint_png") || case.starts_with("png_") {
        println!("PERF_ORDER {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,"metrics":&samples.orders}));
    }
    if let Some(metrics) = samples.correction.as_ref() {
        println!("PERF_CORRECTION {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,"metrics":metrics,
            "full_passes":&samples.full_passes}));
    }
    if samples.phase.is_some() {
        assert!(samples.values.iter().all(|(phase, _, _, _)| matches!(phase, Some("initial" | "update" | "steady"))), "every sample belongs to one disjoint phase");
        for phase in ["initial", "update"] {
            assert_eq!(samples.values.iter().filter(|(label, index, _, _)| *label == Some(phase) && *index == Stage::PngCorrection as usize).count(), 1, "one real correction in {phase}");
        }
    }
    let mut counts = Vec::new();
    let mut phase_rows = 0usize;
    for (stage, name) in NAMES.iter().enumerate() {
        if samples.phase.is_some() {
            let total: (usize, u128) = samples.values.iter().filter(|(_, index, _, _)| *index == stage)
                .fold((0, 0), |(n, sum), (_, _, us, _)| (n + 1, sum + us));
            let partition = ["initial", "update", "steady"].into_iter().fold((0, 0), |(n, sum), phase| {
                samples.values.iter().filter(|(label, index, _, _)| *index == stage && *label == Some(phase))
                    .fold((n, sum), |(n, sum), (_, _, us, _)| (n + 1, sum + us))
            });
            assert_eq!(total, partition, "phase partition lost/doubled {name} samples or time");
        }
        // The original total record remains byte-schema compatible. Phase
        // records partition the same observations; they are not extra samples.
        for phase in [None, Some("initial"), Some("update"), Some("steady")] {
            let mut values: Vec<_> = samples.values.iter()
                .filter(|(label, index, _, _)| *index == stage && (phase.is_none() || *label == phase))
                .map(|(_, _, us, _)| *us).collect();
            if values.is_empty() { continue; }
            let n = values.len();
            let distribution = super::fixture_distribution(&mut values);
            if let Some(phase) = phase {
                phase_rows += 1;
                println!("PERF_PHASE_CSV,{case},{size},{repeat},{phase},{name},{distribution}");
            } else {
                println!("PERF_CSV,{case},{size},{repeat},{name},{distribution}");
                counts.push((*name, n));
            }
        }
    }
    println!("PERF_METRICS_END,{case},{size},{repeat},total_rows={},phase_rows={phase_rows},samples={}", counts.len(), samples.values.len());
    counts
}
