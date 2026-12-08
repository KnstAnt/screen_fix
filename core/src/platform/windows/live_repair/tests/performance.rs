//! Manual metadata/PNG-owner measurements. These exercise unchanged production
//! owners, not a simulator, and deliberately make no machine-speed assertion.
use super::*;
use super::super::super::{video_diagnostics as timing, still_png, readback::fixture_pixels};
use crate::package::{ArtifactKind, journal::{JournalLimits, JournalOwner}, metadata::{AttemptLayout, ImageFile}};
use std::{sync::mpsc::sync_channel, time::Instant};

fn measured(counts: &[(&str, usize)], stage: &str) -> usize {
    counts.iter().find(|(name, _)| *name == stage).map_or(0, |(_, n)| *n)
}
fn header() {
    println!("PERF_WORKLOAD,version=2,seed=0,repeat=3,queue=20,pixels=8x6,video_codec=excluded,png_codec=native,gate=reported_separately");
    println!("PERF_CSV_HEADER,case,size,repeat,phase,n,total_us,p50_us,p95_us,max_us");
    println!("PERF_PHASE_CSV_HEADER,case,size,repeat,work_phase,stage,n,total_us,p50_us,p95_us,max_us");
}

#[test]
#[ignore = "manual Windows registration row/sync measurement; enable runner -Stress"]
fn registration_dependency_stress_matrix() {
    header();
    for size in [1_usize, 128, 589, 1000] {
        for repeated in [false, true] {
            for repeat in 0..3 {
                let f = Fixture::performance(); let _disk = HealthyDisk::start(&f);
                let (mut summary, row, released) = handoff_fixture(&f, MonitorId(1), SegmentId(1));
                summary.frame_count = size as u64;
                summary.local_end_100ns = size as i64 * 333_333;
                summary.encoding.as_mut().unwrap().fps = 30;
                summary.encoding.as_mut().unwrap().capacity.segment_pictures = size as u64;
                summary.encoding.as_mut().unwrap().capacity.staged_slots = size as u64 * 2;
                let rows: Vec<_> = (0..size).map(|index| {
                    let mut next = row.clone();
                    next.slot = index as u64;
                    next.pts_us = SessionTimeUs(100 + index as i64 * 33_333);
                    next.frame_in_segment = Some(index as u64);
                    next.pts_100ns = Some(index as i64 * 333_333);
                    next.duration_100ns = Some(333_333);
                    next.receipt = SessionTimeUs(100 + (index as i64 + 1) * 33_333);
                    next.slot_decided_t_us = next.receipt;
                    next.repeated = Some(repeated && index != 0);
                    if !repeated {
                        next.frame_id.as_mut().unwrap().sequence = FrameSequence(index as u64 + 1);
                        next.source_t_us = Some(SessionTimeUs(100 + index as i64 * 33_333));
                        next.capture_recv_t_us = Some(SessionTimeUs(101 + index as i64 * 33_333));
                    }
                    next
                }).collect();
                let case = if repeated { "register_repeated" } else { "register_distinct" };
                println!("PERF_ENV {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,"fixture_root":f.root}));
                timing::fixture_begin();
                f.handle.register_video(&summary, &rows, 0).unwrap_or_else(|error| panic!("{error}"));
                let _ = timing::fixture_end(case, size, repeat);
                // Internal phases/marker layout are measurements, not outcomes.
                assert_eq!(fs::read(&released).unwrap(), b"released");
                let mut journal = crate::package::revocation::rows::Rows::open(
                    &f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap();
                for (index, row) in rows.iter().enumerate() {
                    let mut expected = serde_json::to_value(row).unwrap();
                    expected["seq"] = serde_json::json!(index + 1);
                    expected["recv_t_us"] = serde_json::json!(row.receipt.0);
                    expected["decision_grace_us"] = serde_json::json!(0);
                    assert_eq!(journal.next(&|| Ok(())).unwrap(), Some(expected), "transferred frame {index}");
                }
                assert!(journal.next(&|| Ok(())).unwrap().is_none(), "unexpected extra mapping");
                let unique = if repeated { 1 } else { size };
                assert!(!f.handle.0.worker.attempt_failed());
                println!("PERF_COUNTS,{case},{size},{repeat},unique_sources={unique},confirmed_rows={size}");
            }
        }
    }
}

#[test]
#[ignore = "manual Windows real PNG loop with live correction; enable runner -Stress"]
fn png_live_correction_stress_matrix() {
    header();
    for size in [1_usize, 20, 80] {
        for late in [false, true] {
            for repeat in 0..3 {
                png_case(size, late, repeat);
            }
        }
    }
}
fn png_case(size: usize, late: bool, repeat: usize) {
    use super::super::super::pipeline::Dispatcher;
    use std::io::Write;
    let f = Fixture::performance(); let _disk = HealthyDisk::start(&f);
    f.read(0, 0, true); f.read(100, 100, true);
    let dispatcher = Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
    f.handle.0.worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
    let layout = AttemptLayout::still_fixture(f.root.clone());
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let provenance = f.root.join("raw/image_provenance.jsonl");
    let mut output = fs::File::create_new(&provenance).unwrap();
    let files: Vec<_> = (1..=size).map(|index| {
        let file = format!("raw/images/{index:064x}.png");
        // Correction consumes immutable occurrence metadata, never PNG bytes.
        // Queue jobs below use the actual native PNG encoder and durable writer.
        fs::write(f.root.join(&file), b"already published fixture image").unwrap();
        writeln!(output, "{}", serde_json::json!({"seq":index,"file":file,
            "capture_source":"ordinary","frame_id":frame(index as u64,150).id,
            "admission_epoch":1,"source_t_us":150,"source_uncertainty_us":0,
            "approval_generation":1,"published":true})).unwrap();
        file
    }).collect();
    output.sync_all().unwrap(); drop(output);
    let (journal, journal_owner) = JournalOwner::spawn(StreamId::Stills,
        f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri()),
        JournalLimits::for_stream(StreamId::Stills), |_| {}).unwrap();
    let (png, lanes, mut worker) = still_png::Worker::new(1);
    worker.attach_live(f.policy.clone()).unwrap_or_else(|e| panic!("{e}"));
    let mut history = cache::History::default();
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    worker.fixture_resume_provenance(&f.root, size as u64, files.iter().map(|file| ImageFile {
        file: file.clone(), bytes: fs::metadata(f.root.join(file)).unwrap().len(), width: 320, height: 240,
    }).collect()).unwrap();
    let (entered, iterations) = sync_channel(0);
    let (resume, next) = sync_channel(0);
    worker.fixture_iteration(entered, next);
    worker.fixture_measurement_phases();
    let tickets: Vec<_> = (0..20).map(|index| {
        let mut pixels = fixture_pixels(1000 + index);
        pixels.metadata.source_t_us = SessionTimeUs(420);
        pixels.metadata.recv_t_us = SessionTimeUs(421);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        let ticket = png.request(pixels, still_png::Priority::BeforeSeen, true, None).unwrap();
        worker.receive_jobs();
        ticket
    }).collect();
    let case = if late { "png_late" } else { "png_stable" };
    println!("PERF_ENV {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,"fixture_root":f.root}));
    println!("PERF_NA,{case},{size},{repeat},png_source_age,synthetic_evidence_clock_not_live_qpc");
    thread::scope(|scope| {
        let (png, lanes, resume, iterations, tickets) = (png, lanes, resume, iterations, tickets);
        let session = &f.handle.0.worker;
        let wall = Instant::now();
        let task = scope.spawn(move || {
            timing::fixture_begin();
            timing::fixture_phase("initial");
            let result = worker.run(&layout, journal, session);
            let counts = timing::fixture_end(case, size, repeat);
            (result, counts)
        });
        // The first real correction runs while all twenty jobs are queued.
        // The seam is AFTER correction, so no artificial wait enters its spans.
        let (evaluated, pending) = iterations.recv_timeout(Duration::from_secs(120)).expect("initial real correction did not finish");
        let mut gate = Instant::now(); let mut gate_us = 0_u128;
        assert_eq!(evaluated, size as u64);
        assert!(!pending, "initial correction must decide the seeded occurrences");
        assert!(files.iter().all(|file| f.root.join(file).is_file()));
        assert!(tickets.iter().all(|ticket| ticket.poll().is_none()));
        if late {
            // This source follows the last accepted read at 100; unlike the
            // settled-late case it invalidates source 150. New jobs at 420 stay allowed.
            f.event(120, 200); f.read(210, 210, false); f.read(300, 300, true);
        }
        f.read(400, 400, true);
        f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
        gate_us += gate.elapsed().as_micros(); resume.send(()).unwrap();
        let mut done = [false; 20];
        while done.iter().any(|complete| !complete) {
            iterations.recv_timeout(Duration::from_secs(120)).expect("real PNG loop did not progress");
            gate = Instant::now();
            // Only a hang watchdog, not a phase/throughput acceptance threshold.
            // Iteration counts depend on unrelated wakes and readiness, not just jobs.
            assert!(wall.elapsed() < Duration::from_secs(300), "PNG fixture watchdog: inspect pending stages; not a speed assertion");
            for (index, ticket) in tickets.iter().enumerate() {
                if !done[index] {
                    if let Some(outcome) = ticket.poll() {
                        assert!(matches!(outcome, still_png::Outcome::Saved { reused: false, .. }), "{outcome:?}");
                        done[index] = true;
                    }
                }
            }
            // Every post-correction gate precedes the next job publication.
            // Check the ordering contract at each gate, independent of loop count.
            for (index, file) in files.iter().enumerate() {
                assert_eq!(f.root.join(file).exists(), !late, "late correction must finish before the next queued publication");
                assert_eq!(f.handle.image_withdrawn(frame(index as u64 + 1,150).id), late);
            }
            if done.iter().all(|complete| *complete) { gate_us += gate.elapsed().as_micros(); break; }
            gate_us += gate.elapsed().as_micros(); resume.send(()).unwrap();
        }
        drop(png); drop(lanes); drop(resume); drop(iterations);
        let ((counters, images, result), counts) = task.join().unwrap();
        result.unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(counters.jobs_offered, 20); assert_eq!(counters.jobs_accepted, 20);
        assert_eq!(counters.new_images, 20); assert_eq!(counters.failed_jobs, 0);
        assert_eq!(counters.dropped_at_processing, 0); assert_eq!(counters.pending_at_exit, 0);
        assert_eq!(images.len(), 20 + if late { 0 } else { size });
        for file in &files { assert_eq!(images.iter().any(|image| &image.file == file), !late); }
        assert_eq!(measured(&counts, "png_source_age"), 0, "synthetic source age must never be reported as a real latency");
        // Preserve phase measurements without requiring a particular correction
        // decomposition, number of scans, writes or syncs.
        println!("PERF_LOOP,{case},{size},{repeat},wall_including_gate_us={},observer_gate_us={gate_us},queue_wait_including_gate_max_us={},queue_peak={},new_images={}",
            wall.elapsed().as_micros(), counters.queue_wait_max_us, counters.queue_peak, counters.new_images);
    });
    journal_owner.finish().unwrap();
    assert!(!f.handle.0.worker.attempt_failed());
    let mut committed = crate::package::revocation::rows::Rows::open(&provenance).unwrap();
    let mut count = 0; while committed.next(&|| Ok(())).unwrap().is_some() { count += 1; }
    assert_eq!(count, size + 20, "every saved job must retain its complete provenance row");
}
