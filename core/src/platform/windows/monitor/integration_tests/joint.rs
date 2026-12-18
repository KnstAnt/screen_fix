//! Real capture-side conversion/queue/PNG owners plus released-file handoff.
//! Both feeds are synthetic. The 4K variant also runs the software MFT and MP4 sink.
#[path = "joint_codec.rs"]
mod codec;
use super::*;
use crate::package::{ArtifactKind, metadata::{SegmentSummary, SegmentEncoding, Geometry}};
use crate::protocol::{SegmentId, UncertaintyUs};
use super::super::super::video_diagnostics::{self as timing, Stage};
use std::{cell::RefCell, fs, sync::mpsc};

thread_local! { static SENDS: RefCell<Option<[u64; 3]>> = const { RefCell::new(None) }; }
pub(in crate::platform::windows::monitor) fn send_outcome(outcome: usize) {
    SENDS.with(|value| { if let Some(counts) = value.borrow_mut().as_mut() { counts[outcome] += 1; } });
}
struct StopConsumer(Option<mpsc::Sender<()>>, Arc<pipeline::Wake>);
impl Drop for StopConsumer { fn drop(&mut self) { if let Some(sender) = self.0.take() { let _ = sender.send(()); self.1.publish(); } } }

/// Workload contract: 60 fixed offer windows over a 600-slot feed. Offer at
/// the first available frame in each window; never replay expired windows in a
/// burst. Missing windows remain visible instead of extending the workload.
#[derive(Default)]
struct PngSchedule {
    last_window: Option<u64>,
    offered: [u64; 4],
    retained: [u64; 4],
}
impl PngSchedule {
    fn offer(&mut self, slot: u64) -> Option<usize> {
        if slot >= 600 { return None; }
        let window = slot / 10;
        if self.last_window.is_some_and(|last| window <= last) { return None; }
        self.last_window = Some(window);
        let quarter = (slot / 150) as usize;
        self.offered[quarter] += 1;
        Some(quarter)
    }
}
/// One bounded diagnostic record survives ordinary Rust failures before the
/// outer native-resource guard aborts. Never claim that this guard drains GPU work.
#[derive(Default)]
struct FeedDiagnostic {
    phase: &'static str,
    generated: u64,
    missed: u64,
    native_missed: u64,
    prepare_blocked: u64,
    reads: u64,
    schedule: PngSchedule,
    // count, total_us, max_us; feed service / feed refresh / image / publication / drain refresh.
    work: [[u64; 3]; 5],
}
impl FeedDiagnostic {
    fn elapsed(&mut self, stage: usize, began: Instant) {
        let us = began.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        let row = &mut self.work[stage]; row[0] += 1; row[1] += us; row[2] = row[2].max(us);
    }
}
impl Drop for FeedDiagnostic {
    fn drop(&mut self) {
        eprintln!("PERF_JOINT_FEED {}", serde_json::json!({"phase":self.phase,
            "panicking":std::thread::panicking(),"generated":self.generated,"missed_source_slots":self.missed,
            "native_missed":self.native_missed,"prepare_blocked":self.prepare_blocked,"observed_read_attempts":self.reads,
            "png_offered_quarters":self.schedule.offered,"png_retained_quarters":self.schedule.retained,
            "png_planned_windows":60,"png_unoffered_windows":60-self.schedule.offered.iter().sum::<u64>(),
            "work_columns":["count","total_us","max_us"],"service":self.work[0],
            "feed_policy_refresh":self.work[1],"image":self.work[2],"publication":self.work[3],"drain_policy_refresh":self.work[4]}));
    }
}

fn register(live: &LiveFixture, segment: u32, frames: &[FrameMetadata],
    inspect: &mut impl FnMut(MonitorId, SegmentId) -> std::io::Result<(u64, crate::package::revocation::rows::Rows)>) {
    assert!(!frames.is_empty());
    let rows: Vec<_> = frames.iter().enumerate().map(|(index, metadata)| {
        // Handoff fixture rows preserve actual capture IDs/times. Slot numbering
        // models the released fragment, not actual Video::run slot selection.
        let slot = slots::Slot { index: index as u64, start: metadata.source_t_us,
            end: SessionTimeUs(metadata.source_t_us.0 + 33_333) };
        let mut row = slots::Row::pending(metadata.id.monitor, metadata.admission, slot,
            metadata.recv_t_us, metadata.recv_t_us, Some(slots::Source { metadata, change: None, repeated: false }), Some(false));
        row.verified(SegmentId(segment), index as u64, index as i64 * 333_333, 333_333);
        row
    }).collect();
    let summary = SegmentSummary { monitor: MonitorId(1), segment: SegmentId(segment), frame_count: rows.len() as u64,
        common_start_us: frames[0].source_t_us, local_end_100ns: rows.len() as i64 * 333_333, published_bytes: Some(8),
        encoding: Some(SegmentEncoding { admission_epoch: frames[0].admission, first_frame: frames[0].id,
            first_geometry: frames[0].geometry.id.epoch, fps: 30, software: false,
            configured_peak_bitrate: 1_000_000, configured_mean_bitrate: 1_000_000,
            capacity: video::capacity_for(30), slot_decision_grace_us: 0, rejected_encoders: Vec::new() }),
        geometry: Geometry { display_id: "joint-fixture".into(), desktop_rect: [0,0,128,64], source_size: [128,64],
            video_size: [128,64], content_rect: None, video_scale: None } };
    let path = live.root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: summary.segment }.relative_uri());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Same released-file premise as handoff_fixture: metadata IO only, no codec claim.
    let mut file = fs::File::create_new(&path).unwrap();
    use std::io::Write;
    file.write_all(b"released").unwrap(); file.sync_all().unwrap(); drop(file);
    live.handle.register_video(&summary, &rows, 0).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(fs::read(path).unwrap(), b"released");
    check_rows(&summary, &rows, inspect);
}

fn check_rows(summary: &SegmentSummary, rows: &[slots::Row],
    inspect: &mut impl FnMut(MonitorId, SegmentId) -> std::io::Result<(u64, crate::package::revocation::rows::Rows)>) {
    let (first, mut journal) = inspect(summary.monitor, summary.segment).unwrap();
    for (index, row) in rows.iter().enumerate() {
        let mut expected = serde_json::to_value(row).unwrap();
        expected["seq"] = serde_json::json!(first + index as u64 + 1);
        expected["recv_t_us"] = serde_json::json!(row.receipt.0);
        expected["decision_grace_us"] = serde_json::json!(0);
        assert_eq!(journal.next(&|| Ok(())).unwrap(), Some(expected), "transferred frame {index}");
    }
    assert!(journal.next(&|| Ok(())).unwrap().is_none());
}

#[test]
#[ignore = "manual real VideoFeed/PNG/correction/registration load; codec and verifier excluded; enable -Stress"]
fn joint_capture_registration_stress() {
    run_joint(false);
}

#[test]
#[ignore = "manual 4K software H.264, PNG, event journals and MP4 rotation; enable -Stress"]
fn joint_capture_registration_4k_stress() {
    run_joint(true);
}

fn run_joint(software: bool) {
    let fps = if software { 15_u64 } else { 60 };
    let scheduled = 10 * fps;
    let size = if software { gpu_matrix::UHD } else { SIZE };
    const BATCH: usize = 128;
    let mut registrations = Vec::new();
    let mut selected = 0_u64;
    let mut selection_rejected = 0_u64;
    let mut violations: Vec<&str> = Vec::new();
    let mut video_accounting = None;
    let (result, capture) = with_owner_format(software, false, true, software.then_some((size, fps as u32)), |mut owner, mut cpu, open, mut receive, _, _, live, mut marks| {
        let mut live = live.unwrap();
        let mut events = live.events.take();
        let sources = software.then(|| gpu_matrix::nv12_map::sources(&owner.device, size));
        let download = software.then(|| {
            let jobs = controlled_downloads(&mut owner);
            thread::spawn(move || readback::fixture_download_worker(jobs))
        });
        let disk_gate = live.disk_gate.clone();
        println!("PERF_ENV {}", serde_json::json!({"case":"joint","repeat":0,"fixture_root":"redacted",
            "fps":fps,"scheduled":scheduled,"registration_batch":if software { codec::BATCH } else { BATCH },"queue_capacity":pipeline::channel::CAPACITY,
            "png_clock_hz":60,"png_offer_window_slots":10,"png_planned_windows":60,"png_offer_policy":"first_available_frame_no_catchup","pixels":if software { "3840x2160" } else { "128x64" },
            "pattern":if software { "alternating_checkerboard_with_counter" } else { "sequence_mod_256" },"clock":"live_qpc",
            "codec":if software { "software_h264" } else { "excluded" },
            "verifier":if software { "h264_headers_pts_and_published_rows" } else { "excluded" },"final_video_slot_verdicts":"excluded"}));
        SENDS.with(|value| *value.borrow_mut() = Some([0; 3]));
        let mut diag = FeedDiagnostic::default();
        diag.phase = "feed";
        let begin = Instant::now();
        let (consumed, intervals, feed_end) = thread::scope(|scope| {
            // Created inside the scope so panic drops the stop sender before join.
            let (stop, ending) = mpsc::channel();
            let wake = owner.video.target.send.receiver_wake().clone();
            let stop = StopConsumer(Some(stop), wake.clone());
            let consumer = scope.spawn(move || {
                timing::fixture_begin();
                receive.bind();
                if software {
                    let count = codec::record(live, receive, ending, wake).unwrap_or_else(|e| panic!("{e}"));
                    let intervals = timing::fixture_intervals(Stage::VideoRegister);
                    timing::fixture_end("joint_register", scheduled as usize, 0);
                    return (count, intervals);
                }
                let mut inspect = live.handle.fixture_video_reader();
                let mut batch = Vec::with_capacity(BATCH); let mut segment = 0; let mut count = 0_u64;
                let mut stopping = false;
                loop {
                    stopping |= !matches!(ending.try_recv(), Err(mpsc::TryRecvError::Empty));
                    match receive.try_recv() {
                        Ok(video::Observation { input, metadata, .. }) => {
                            drop(input); // never retain native/GPU input across registration IO
                            batch.push(metadata); count += 1;
                            if batch.len() == BATCH { segment += 1; register(&live, segment, &batch, &mut inspect); batch.clear(); }
                        },
                        Err(concurrent_queue::PopError::Empty) if !stopping => receive.wait(Some(std::time::Instant::now() + Duration::from_millis(20))),
                        Err(_) => break,
                    }
                }
                if !batch.is_empty() { segment += 1; register(&live, segment, &batch, &mut inspect); }
                let intervals = timing::fixture_intervals(Stage::VideoRegister);
                let counts = timing::fixture_end("joint_register", scheduled as usize, 0);
                let _ = counts; // Timings are observations, not required implementation steps.
                (count, intervals)
            });
            let mut next = 0;
            while next < scheduled {
                let now = Instant::now();
                let work_begin = Instant::now();
                diag.phase = "feed_service";
                // No driver completion wait in the feed: service what is ready,
                // then account the schedule independently of consumer progress.
                owner.pipeline.as_ref().unwrap().service();
                owner.completion.service().unwrap_or_else(|e| panic!("{e}"));
                owner.service_ready(open, now).unwrap_or_else(|e| panic!("{e}"));
                cpu.service(&mut owner, open);
                diag.elapsed(0, work_begin);
                // Ready-work service can consume an entire scheduled interval.
                // Reobserve the schedule before refreshing policy or generating.
                let due = (begin.elapsed().as_nanos() * u128::from(fps) / 1_000_000_000) as u64;
                if due >= scheduled { diag.missed += scheduled - next; break; }
                if due >= next {
                    let work_begin = Instant::now();
                    diag.phase = "policy_refresh";
                    joint_refresh(owner.frame_policy, owner.worker, open, &disk_gate); diag.reads += 1;
                    diag.elapsed(1, work_begin);
                    diag.missed += due - next; next = due + 1;
                    let work_begin = Instant::now();
                    diag.phase = "image";
                    // Match CaptureOwner::run: retire/transfer old native history
                    // before copying another source. A busy pool misses this fixed
                    // offer slot; do not extend/replay the workload or wait for GPU.
                    let ready = owner.images.native.free_destinations() != 0;
                    let image = if ready {
                        if let Some(pair) = &sources {
                            let source = &pair[(due % 2) as usize];
                            codec::stamp(&owner, source, due as u32);
                            image_from_source(&owner, open, due + 1, 0, source)
                        } else { try_image(&owner, open, due + 1, 0) }
                    }
                        else { diag.prepare_blocked += 1; None };
                    diag.elapsed(2, work_begin);
                    if let Some((texture, mut metadata)) = image {
                        metadata.source_uncertainty_us = Some(UncertaintyUs(0));
                        let work_begin = Instant::now();
                        diag.phase = "publication";
                        let frame = owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
                            size, Instant::now(), owner.counters, &open, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
                        owner.still_event(frame.expect("admitted fixture frame"));
                        diag.elapsed(3, work_begin);
                        diag.generated += 1;
                        // Attribute selection to actual wall time after potentially
                        // expensive service/publication, never to a stale due slot.
                        let png_slot = (begin.elapsed().as_nanos() * 60 / 1_000_000_000) as u64;
                        if let Some(quarter) = diag.schedule.offer(png_slot) {
                            if let Some(input) = &mut events {
                                input.try_submit(metadata.recv_t_us, serde_json::json!({
                                    "kind":"fixture_next", "event_index":selected+1,
                                    "source_t_us":metadata.source_t_us.0, "frame_id":metadata.id,
                                })).unwrap();
                            }
                            if cpu.select(&mut owner, &metadata) {
                                diag.schedule.retained[quarter] += 1;
                            } else { selection_rejected += 1; }
                            selected += 1;
                        }
                    } else { diag.missed += 1; if ready { diag.native_missed += 1; } }
                }
                let deadline = begin + Duration::from_nanos(next * 1_000_000_000 / fps);
                owner.pipeline.as_ref().unwrap().wait(Some(deadline));
            }
            let feed_end = Instant::now();
            diag.phase = "drain";
            let watchdog = Instant::now() + Duration::from_secs(300);
            let mut next_read = Instant::now();
            while owner.video.pending[0].is_some() || owner.readbacks.has_pending() || !cpu.drained() {
                diag.phase = "drain";
                let now = Instant::now();
                if now >= watchdog {
                    eprintln!("PERF_LAST phase=joint_drain expected=drained actual=pending reason=watchdog video={} readback={} observations={} generated={} missed={}",
                        owner.video.pending[0].is_some(), owner.readbacks.has_pending(), !cpu.drained(), diag.generated, diag.missed);
                }
                assert!(now < watchdog, "joint drain watchdog, not a throughput threshold");
                owner.pipeline.as_ref().unwrap().service();
                owner.completion.service().unwrap_or_else(|e| panic!("{e}"));
                if Instant::now() >= next_read {
                    let work_begin = Instant::now();
                    diag.phase = "policy_refresh";
                    joint_refresh(owner.frame_policy, owner.worker, open, &disk_gate); diag.reads += 1;
                    diag.elapsed(4, work_begin);
                    next_read = Instant::now() + Duration::from_millis(100);
                }
                owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
                cpu.service(&mut owner, open);
                owner.pipeline.as_ref().unwrap().wait(Some((Instant::now() + Duration::from_millis(10)).min(watchdog)));
            }
            diag.phase = "consumer_join";
            drop(stop);
            eprintln!("PERF_LAST phase=joint_feed_drained generated={} missed={} reads={}", diag.generated, diag.missed, diag.reads);
            let (consumed, intervals) = consumer.join().unwrap();
            (consumed, intervals, feed_end)
        });
        drop(events);
        registrations = intervals;
        let sent = SENDS.with(|value| value.borrow_mut().take().unwrap());
        // Collect contract failures; report all evidence and close owners before
        // asserting. Workload coverage failures are distinct from data accounting.
        if diag.generated + diag.missed != scheduled { violations.push("source_accounting"); }
        if consumed != sent[0] { violations.push("consumer_accounting"); }
        video_accounting = Some((diag.generated, consumed, sent, begin, feed_end));
        if sent[2] != 0 { violations.push("consumer_disconnected_before_drain"); }
        if diag.schedule.offered.iter().any(|n| *n == 0) { violations.push("workload_png_offer_coverage"); }
        if diag.schedule.retained.iter().any(|n| *n == 0) { violations.push("workload_png_retained_coverage"); }
        if !registrations.iter().any(|(start, _)| *start < feed_end) { violations.push("workload_registration_outside_feed"); }
        let timeline = slots::Timeline::new(SessionTimeUs(0), if software { 15 } else { 30 }).unwrap_or_else(|e| panic!("{e}"));
        let evidence = slots::Evidence::new(256);
        marks.apply(open.boundary.epoch, timeline, &evidence).unwrap_or_else(|e| panic!("{e}"));
        let latest = timeline.containing(current(open)).unwrap_or_else(|e| panic!("{e}"));
        let first = latest.saturating_add(1).saturating_sub(evidence.slots());
        let mut pressure_slots = [0_u64; 2];
        for slot in first..=latest {
            match evidence.pressure(slot) {
                Some(slots::Missing::QueuePressure) => pressure_slots[0] += 1,
                Some(slots::Missing::ConversionPressure) => pressure_slots[1] += 1,
                _ => {},
            }
        }
        println!("PERF_JOINT {}", serde_json::json!({"case":"joint","repeat":0,"scheduled":scheduled,
            "generated":diag.generated,"observed_read_attempts":diag.reads,"missed_source_slots":diag.missed,"native_missed":diag.native_missed,"prepare_blocked":diag.prepare_blocked,"consumed":consumed,
            "send_ok":sent[0],"send_evicted_oldest":sent[1],"send_disconnected":sent[2],"capture_counters":"PERF_JOINT_RESULT_after_owner_finish",
            "png_selection_offered":selected,"png_selection_rejected":selection_rejected,"png_offered_quarters":diag.schedule.offered,"png_retained_quarters":diag.schedule.retained,"violations":violations,"feed_us":feed_end.duration_since(begin).as_micros(),
            "evidence_window_first":first,"evidence_window_last":latest,"evidence_queue_slots":pressure_slots[0],
            "evidence_conversion_slots":pressure_slots[1],"evidence_scope":"current_ring_only_not_whole_run"}));
        diag.phase = "owner_finish";
        eprintln!("PERF_LAST phase=joint_consumer_closed consumed={consumed}");
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
        if let Some(download) = download { download.join().unwrap(); }
        diag.phase = "closed";
    });
    let (generated, consumed, sent, begin, feed_end) = video_accounting.unwrap();
    let png_during_feed = result.published.iter().filter(|(_, end)| *end >= begin && *end <= feed_end).count();
    if software && png_during_feed == 0 { violations.push("workload_png_outside_feed"); }
    // A successful replacement admits one frame and removes one from the FIFO.
    // Conversion pressure is counted before submission and cannot include it.
    if generated != consumed + sent[1] + capture.video_pressure + capture.video_discarded
        + capture.rejected_approval { violations.push("video_accounting"); }
    // Outcome contracts survive implementations that eliminate correction work.
    // Do not require a particular internal phase or a minimum processing duration.
    if result.counters.new_images + result.counters.deduplicated_jobs == 0 { violations.push("workload_no_published_png"); }
    if software && registrations.len() < 2 { violations.push("no_rotation"); }
    if software && result.counters.new_images == 0 { violations.push("no_4k_png"); }
    if result.counters.jobs_offered == 0 { violations.push("workload_no_png_jobs"); }
    if result.counters.jobs_offered != result.counters.jobs_accepted + result.counters.jobs_rejected {
        violations.push("png_admission_accounting");
    }
    if result.counters.jobs_accepted != result.counters.new_images + result.counters.deduplicated_jobs
        + result.counters.dropped_at_processing + result.counters.failed_jobs + result.counters.jobs_evicted
        + result.counters.pending_at_exit as u64 { violations.push("png_terminal_accounting"); }
    if result.counters.pending_at_exit != 0 { violations.push("png_pending_after_drain"); }
    if result.counters.failed_jobs != 0 { violations.push("png_failed_jobs"); }
    let overlap = registrations.iter().flat_map(|(a,b)| result.correction.iter().map(move |(c,d)| {
        b.min(d).saturating_duration_since(*a.max(c)).as_micros()
    })).sum::<u128>();
    println!("PERF_JOINT_RESULT {}", serde_json::json!({"case":"joint","repeat":0,"png":result.counters,"capture":capture,"capture_scope":"after_owner_finish",
        "register_calls":registrations.len(),"png_during_feed":png_during_feed,"correction_calls":result.correction.len(),"observed_overlap_us":overlap,
        "overlap_requirement":"observational_zero_allowed_after_optimization","png_selected":selected,"phase_counts":result.phases,"violations":violations}));
    if let Some(first) = violations.first() {
        eprintln!("PERF_LAST phase=joint_verify expected_violations=0 actual={} reason={first} generated={generated} consumed={consumed} evicted={} pending={} failed={}",
            violations.len(), sent[1], result.counters.pending_at_exit, result.counters.failed_jobs);
    }
    assert!(violations.is_empty(), "joint contracts failed: {} (see PERF_JOINT records)", violations.join(","));
}

#[test]
fn png_schedule_survives_skipped_exact_slots_without_replaying_windows() {
    let mut schedule = PngSchedule::default();
    assert_eq!(schedule.offer(3), Some(0));
    assert_eq!(schedule.offer(9), None);
    assert_eq!(schedule.offer(27), Some(0));
    assert_eq!(schedule.offered.iter().sum::<u64>(), 2); // window 10..20 remains missed
    assert_eq!(schedule.offer(151), Some(1));
    assert_eq!(schedule.offer(303), Some(2));
    assert_eq!(schedule.offer(459), Some(3));
    assert_eq!(schedule.offered, [2, 1, 1, 1]);
}

#[test]
fn png_schedule_rejected_selection_does_not_certify_retained_coverage() {
    let mut schedule = PngSchedule::default();
    for slot in [1, 151, 301, 451] { assert!(schedule.offer(slot).is_some()); }
    assert_eq!(schedule.offered, [1; 4]);
    assert_eq!(schedule.retained, [0; 4]);
    assert_eq!(schedule.offer(451), None); // rejection does not trigger an unbounded retry
}

#[test]
fn png_schedule_has_fixed_horizon_and_at_most_sixty_offers() {
    let mut schedule = PngSchedule::default();
    for slot in 0..700 { let _ = schedule.offer(slot); }
    assert_eq!(schedule.offered, [15; 4]);
    assert_eq!(schedule.offer(599), None);
    assert_eq!(schedule.offer(600), None);
}
