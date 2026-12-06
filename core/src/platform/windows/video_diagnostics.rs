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
    VideoNext, VideoPermission, VideoClose, VideoVerdict, VideoRegister, MftOutput, MftInput, CodecPark, PngCorrection, PngAttempt, PngPermission, PngHash, PngWrite, PngSync, PngProvenance, PngPark, HistoryLookup, HistorySync, HistoryIngest, HistoryProve, HistoryAdopt, HistoryMutex, HistoryBusy, VideoLate, VideoPressureEvidence, VideoQueueEvidence, VideoConversionEvidence, PngPendingPermission, PngPendingRate, PngSaved, PngReused, PngDropped, PngFailed, PngQueueAge, PngSourceAge, PngQueued, PngBlockedPermission, PngBlockedRate, PngReady, WaitHistory, WaitEpoch, WaitTime, BundleCorrection, RepairPark, HistoryIndex, HistoryFootprint, HistoryPublish, PngRows, HeadPrepare, HeadLoad, HeadMutation, HeadSpill, HeadFinish, HeadDurableWrite, HeadCatalog, HistoryChange, HistorySnapshot, HistorySnapshotDirectory, HistoryEpochRead, HistoryHeadRead, HistoryDomainRead, HistoryPositiveQuery, PermissionCaptureQuery, HeadDeltaSync, PermissionCaptureReuse, HistoryHeadReuse, HistoryEpochReuse,
    RegisterReserve, RegisterRows, RegisterRowsFinish, RegisterMediaMove, RegisterCurrent, RegisterDependencies, RegisterFrameLink, RegisterReady, RegisterDescriptor, RegisterCommit, BundleMarkCreate, BundleMarkSync, BundleMarkExisting, CorrectionIngest, CorrectionPrepare, CorrectionPending, CorrectionDirty, CorrectionEvaluate, CorrectionState, CorrectionDigest, CorrectionCleanup, PngCorrectionQueueAge, CorrectionLink, CorrectionMarkSync, CorrectionDependency, CorrectionInitialState, StateJsonCreate, StateJsonWrite, StateJsonSync, StateJsonReplace, DependencyJsonCreate, DependencyJsonWrite, DependencyJsonSync, DependencyJsonReplace, RepairJsonCreate, RepairJsonWrite, RepairJsonSync, RepairJsonReplace, PngCorrectionActive,
}
const N: usize = Stage::PngCorrectionActive as usize + 1;
const NAMES: [&str; N] = [
    "capture_stills", "capture_readbacks", "capture_thumbnails", "capture_deliver",
    "capture_staged", "capture_prepare", "capture_dequeue", "capture_approval", "capture_take",
    "capture_iteration", "acquire_output", "create_views", "blit_call", "signal_flush",
    "submit_call", "fence_poll_gap", "fence_not_ready_until", "fence_ready_observed",
    "ready_to_deliver", "encoder_input", "send_input", "approval_deferred",
    "busy_gpu_pending", "busy_ready_uncollected", "busy_probe_error", "software_input_limit", "nv12_texture_limit",
    "capture_park", "capture_copy", "capture_publication_approval", "capture_publish", "no_output_resource", "capture_approval_wait",
    "video_next", "video_permission", "video_close", "video_verdict", "video_register", "mft_output", "mft_input", "codec_park", "png_correction", "png_attempt", "png_permission", "png_hash", "png_write", "png_sync", "png_provenance", "png_park", "history_lookup", "history_sync", "history_ingest", "history_prove", "history_adopt", "history_mutex", "history_busy", "video_late", "video_pressure_evidence", "video_queue_evidence", "video_conversion_evidence", "png_pending_permission", "png_pending_rate", "png_saved", "png_reused", "png_dropped", "png_failed", "png_queue_age", "png_source_age", "png_queued", "png_blocked_permission", "png_blocked_rate", "png_ready", "wait_history", "wait_epoch", "wait_time", "bundle_correction", "repair_park", "history_index", "history_footprint", "history_publish", "png_rows", "head_prepare", "head_load", "head_mutation", "head_spill", "head_finish", "head_durable_write", "head_catalog", "history_change", "history_snapshot", "history_snapshot_directory", "history_epoch_read", "history_head_read", "history_domain_read", "history_positive_query", "permission_capture_query", "head_delta_sync", "permission_capture_reuse", "history_head_reuse", "history_epoch_reuse",
    "register_reserve", "register_rows", "register_rows_finish", "register_media_move", "register_current", "register_dependencies", "register_frame_link", "register_ready", "register_descriptor", "register_commit", "bundle_mark_create", "bundle_mark_sync", "bundle_mark_existing", "correction_ingest", "correction_prepare", "correction_pending", "correction_dirty", "correction_evaluate", "correction_state", "correction_digest", "correction_cleanup", "png_correction_queue_age", "correction_link", "correction_mark_sync", "correction_dependency", "correction_initial_state", "state_json_create", "state_json_write", "state_json_sync", "state_json_replace", "dependency_json_create", "dependency_json_write", "dependency_json_sync", "dependency_json_replace", "repair_json_create", "repair_json_write", "repair_json_sync", "repair_json_replace", "png_correction_active",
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
pub(super) fn owner_record(stage: Stage, elapsed: Duration, id: [u64; 3]) {
    #[cfg(test)] fixture_sample(stage, elapsed.as_micros());
    OWNER.with(|timings| {
        let mut metrics = timings.metrics.borrow_mut(); let metric = &mut metrics[stage as usize];
        if metric.count == 0 || elapsed.as_micros() > metric.max_us {
            metric.max_id = id;
            metric.max_end_us = timings.origin.elapsed().as_micros();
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
    if wait.history { owner_record(Stage::WaitHistory, Duration::ZERO, id); }
    if wait.epoch_registration { owner_record(Stage::WaitEpoch, Duration::ZERO, id); }
    if wait.fence.is_some() { owner_record(Stage::WaitTime, Duration::ZERO, id); }
}

// Opt-in, thread-local, bounded samples for manual measurement fixtures only.
// Production keeps the original fixed-size aggregate and allocates no samples.
#[cfg(test)]
struct FixtureSamples { values: Vec<(Option<&'static str>, usize, u128, Instant)>, phase: Option<&'static str> }
#[cfg(test)]
thread_local! { static FIXTURE_SAMPLES: RefCell<Option<FixtureSamples>> = const { RefCell::new(None) }; }
#[cfg(test)]
fn fixture_sample(stage: Stage, us: u128) {
    FIXTURE_SAMPLES.with(|slot| {
        if let Some(samples) = slot.borrow_mut().as_mut() {
            assert!(samples.values.len() < 262_144, "performance fixture sample bound exceeded; do not silently truncate");
            samples.values.push((samples.phase, stage as usize, us, Instant::now()));
        }
    });
}
#[cfg(test)]
pub(super) fn fixture_begin() {
    FIXTURE_SAMPLES.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(FixtureSamples { values: Vec::new(), phase: None });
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
    if samples.phase.is_some() {
        assert!(samples.values.iter().all(|(phase, _, _, _)| matches!(phase, Some("initial" | "update" | "steady"))), "every sample belongs to one disjoint phase");
        for phase in ["initial", "update"] {
            assert_eq!(samples.values.iter().filter(|(label, index, _, _)| *label == Some(phase) && *index == Stage::PngCorrection as usize).count(), 1, "one real correction in {phase}");
        }
    }
    let mut counts = Vec::new();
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
            values.sort_unstable(); let n = values.len();
            let quantile = |percent: usize| values[(n * percent).div_ceil(100) - 1];
            if let Some(phase) = phase {
                println!("PERF_PHASE_CSV,{case},{size},{repeat},{phase},{name},{n},{},{},{},{}", values.iter().sum::<u128>(), quantile(50), quantile(95), values[n-1]);
            } else {
                println!("PERF_CSV,{case},{size},{repeat},{name},{n},{},{},{},{}", values.iter().sum::<u128>(), quantile(50), quantile(95), values[n-1]);
                counts.push((*name, n));
            }
        }
    }
    counts
}
