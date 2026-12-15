//! Manual metadata/PNG-owner measurements. These exercise unchanged production
//! owners, not a simulator, and deliberately make no machine-speed assertion.
use super::*;
use super::super::super::{video_diagnostics as timing, still_png, readback};
use crate::package::{ArtifactKind, metadata::{AttemptLayout, ImageFile}};
use std::{sync::mpsc::sync_channel, time::Instant};

fn measured(counts: &[(&str, usize)], stage: &str) -> usize {
    counts.iter().find(|(name, _)| *name == stage).map_or(0, |(_, n)| *n)
}
fn header(pixels: &str) {
    println!("PERF_WORKLOAD,version=2,seed=0,repeat=3,queue=20,pixels={pixels},video_codec=excluded,png_codec=native,gate=reported_separately");
    println!("PERF_CSV_HEADER,case,size,repeat,phase,n,total_us,p50_us,p95_us,max_us");
    println!("PERF_PHASE_CSV_HEADER,case,size,repeat,work_phase,stage,n,total_us,p50_us,p95_us,max_us");
}

#[test]
#[ignore = "manual Windows registration row/sync measurement; enable runner -Stress"]
fn registration_dependency_stress_matrix() {
    header("8x6");
    for size in [1_usize, 128, 589, 1000] {
        for repeated in [false, true] {
            for repeat in 0..3 {
                let f = Fixture::performance(0); let _disk = HealthyDisk::start(&f);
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
                println!("PERF_ENV {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,"fixture_root":"redacted"}));
                timing::fixture_begin();
                f.handle.register_video(&summary, &rows, 0).unwrap_or_else(|error| {
                    eprintln!("PERF_LAST phase=video_register case={case} size={size} repeat={repeat} expected=registered actual=error failed={}", f.handle.0.worker.attempt_failed());
                    panic!("{error}")
                });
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
                    let actual = journal.next(&|| Ok(())).unwrap();
                    if actual.as_ref() != Some(&expected) {
                        eprintln!("PERF_LAST phase=video_verify case={case} size={size} repeat={repeat} index={index} expected=matching_frame actual={} reason=journal_mismatch", if actual.is_some() { "different" } else { "missing" });
                    }
                    assert_eq!(actual, Some(expected), "transferred frame {index}");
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
    header("per_env");
    for size in [1_usize, 20, 80] {
        for case in ["png_stable", "png_late", "png_idle", "png_append", "png_withdraw", "png_epoch",
            "png_history", "png_1080", "png_2160"] {
            for repeat in 0..3 {
                png_case(size, case, repeat);
            }
        }
    }
}
fn png_case(size: usize, case: &str, repeat: usize) {
    use super::super::super::pipeline::Dispatcher;
    use std::io::Write;
    let f = Fixture::performance(size); let _disk = HealthyDisk::start(&f);
    let late = case == "png_late";
    let (width, height) = match case { "png_1080" => (1920, 1080), "png_2160" => (3840, 2160), _ => (8, 6) };
    let extent = FrameExtent::new(width, height).unwrap();
    let pool = readback::CpuBuffers::new(readback::image_bytes(extent).unwrap()).unwrap_or_else(|e| panic!("{e}"));
    let budget = std::rc::Rc::new(readback::Budget::default());
    f.read(0, 0, true);
    if case == "png_history" {
        for tick in 1..100 { f.read(tick, tick, true); }
    }
    f.read(100, 100, true);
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
    let (png, lanes, mut worker) = still_png::Worker::new(1);
    let (mut journal, journal_owner) = worker.fixture_journal(f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri()));
    if case == "png_withdraw" {
        for (index, file) in files.iter().enumerate() {
            let row = serde_json::json!({"kind":"still","admission_epoch":1,
                "file":file.strip_prefix("raw/").unwrap(),"frame":{"id":frame(index as u64 + 1,150).id,
                "capture_source":"ordinary","approval_generation":1,"recv_t_us":150,"source_t_us":150}});
            journal.1.try_submit(SessionTimeUs(150), row).unwrap();
        }
    }
    worker.attach_live(&f.policy).unwrap_or_else(|e| panic!("{e}"));
    let mut history = cache::History::default();
    let initial = f.handle.snapshot(false).unwrap();
    let initial_prefix = initial.prefix.readable_prefix();
    let history_started = Instant::now();
    f.advance(&mut history, &initial).unwrap();
    let history_us = history_started.elapsed().as_micros();
    drop(initial);
    worker.fixture_resume_provenance(&f.root, size as u64, files.iter().map(|file| ImageFile {
        file: file.clone(), bytes: fs::metadata(f.root.join(file)).unwrap().len(), width: 320, height: 240,
    }).collect()).unwrap();
    let (entered, iterations) = sync_channel(0);
    let (resume, next) = sync_channel(0);
    worker.fixture_iteration(entered, next);
    worker.fixture_measurement_phases(case == "png_idle");
    let prepared: Vec<_> = (0..20).map(|index| {
        let mut pixels = readback::fixture_pixels_at(1000 + index, &pool, &budget, extent);
        pixels.metadata.source_t_us = SessionTimeUs(420);
        pixels.metadata.recv_t_us = SessionTimeUs(421);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        pixels
    }).collect();
    let tickets: Vec<_> = prepared.into_iter().enumerate().map(|(index, pixels)| {
        let ticket = png.request(pixels, still_png::Priority::BeforeSeen, true).unwrap_or_else(|error| {
            eprintln!("PERF_LAST phase=png_offer case={case} size={size} repeat={repeat} index={index} expected=accepted actual=rejected");
            panic!("{error:?}")
        });
        worker.receive_jobs();
        ticket
    }).collect();
    assert_eq!(pool.used(), 20);
    println!("PERF_ENV {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,"fixture_root":"redacted",
        "width":width,"height":height,"initial_history_rows":initial_prefix.rows,"initial_history_bytes":initial_prefix.bytes,
        "initial_history_us":history_us,"queued":pool.used()}));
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
        eprintln!("PERF_LAST phase=png_wait_initial case={case} size={size} repeat={repeat} expected={size} pending=20");
        let (evaluated, pending) = iterations.recv_timeout(Duration::from_secs(120)).unwrap_or_else(|error| {
            eprintln!("PERF_LAST phase=png_initial case={case} size={size} repeat={repeat} expected={size} actual=unavailable pending=20 reason={error:?}");
            panic!("initial real correction did not finish")
        });
        let mut gate = Instant::now(); let mut gate_us = 0_u128;
        if evaluated != size as u64 || pending {
            eprintln!("PERF_LAST phase=png_initial case={case} size={size} repeat={repeat} expected={size} actual={evaluated} expected_pending=false pending={pending}");
        }
        assert_eq!(evaluated, size as u64);
        assert!(!pending, "initial correction must decide the seeded occurrences");
        assert!(files.iter().all(|file| f.root.join(file).is_file()));
        assert!(tickets.iter().all(|ticket| ticket.poll().is_none()));
        if late {
            // This source follows the last accepted read at 100; unlike the
            // settled-late case it invalidates source 150. New jobs at 420 stay allowed.
            f.event(120, 200); f.read(210, 210, false); f.read(300, 300, true);
        }
        let mut history_update = None;
        match case {
            "png_withdraw" => assert!(f.handle.withdraw_capture(frame(1,150).id, SessionTimeUs(150)).unwrap()),
            "png_epoch" => f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary,
                Some(SessionTimeUs(500))).unwrap_or_else(|error| panic!("{error}")),
            "png_stable" | "png_late" => {
                f.read(400, 400, true);
                let update = f.handle.snapshot(false).unwrap();
                let prefix = update.prefix.readable_prefix();
                let start = Instant::now();
                f.advance(&mut history, &update).unwrap();
                history_update = Some(serde_json::json!({"rows":prefix.rows,"bytes":prefix.bytes,"us":start.elapsed().as_micros()}));
            }
            _ => {}
        }
        gate_us += gate.elapsed().as_micros(); resume.send(()).unwrap();
        let mut done = [false; 20];
        while done.iter().any(|complete| !complete) {
            iterations.recv_timeout(Duration::from_secs(120)).unwrap_or_else(|error| {
                eprintln!("PERF_LAST phase=png_progress case={case} size={size} repeat={repeat} expected=progress actual=unavailable pending={} reason={error:?}", done.iter().filter(|v| !**v).count());
                panic!("real PNG loop did not progress")
            });
            gate = Instant::now();
            // Only a hang watchdog, not a phase/throughput acceptance threshold.
            // Iteration counts depend on unrelated wakes and readiness, not just jobs.
            let elapsed = wall.elapsed();
            if elapsed >= Duration::from_secs(300) {
                eprintln!("PERF_LAST phase=png_progress case={case} size={size} repeat={repeat} expected_us_lt=300000000 actual_us={} pending={} reason=watchdog", elapsed.as_micros(), done.iter().filter(|v| !**v).count());
            }
            assert!(elapsed < Duration::from_secs(300), "PNG fixture watchdog: inspect pending stages; not a speed assertion");
            for (index, ticket) in tickets.iter().enumerate() {
                if !done[index] {
                    if let Some(outcome) = ticket.poll() {
                        if !matches!(outcome, still_png::Outcome::Saved { reused: false, .. }) {
                            let actual = match &outcome {
                                still_png::Outcome::Saved { .. } => "reused",
                                still_png::Outcome::Dropped(_) => "dropped",
                                still_png::Outcome::Failed { .. } => "failed",
                            };
                            eprintln!("PERF_LAST phase=png_ticket case={case} size={size} repeat={repeat} index={index} expected=new actual={actual} pending={}", done.iter().filter(|v| !**v).count());
                        }
                        assert!(matches!(outcome, still_png::Outcome::Saved { reused: false, .. }), "{outcome:?}");
                        done[index] = true;
                    }
                }
            }
            // Every post-correction gate precedes the next job publication.
            // Check the ordering contract at each gate, independent of loop count.
            for (index, file) in files.iter().enumerate() {
                assert!(f.root.join(file).is_file(), "a recent PNG remains until the reference sweep");
                let expected = late || case == "png_withdraw" && index == 0;
                let actual = f.delivered(frame(index as u64 + 1,150).id);
                if actual != expected {
                    eprintln!("PERF_LAST phase=png_withdrawal case={case} size={size} repeat={repeat} index={index} expected={expected} actual={actual}");
                }
                assert_eq!(actual, expected);
            }
            if done.iter().all(|complete| *complete) { gate_us += gate.elapsed().as_micros(); break; }
            gate_us += gate.elapsed().as_micros(); resume.send(()).unwrap();
        }
        drop(png); drop(lanes); drop(resume); drop(iterations);
        eprintln!("PERF_LAST phase=png_tickets_ready case={case} size={size} repeat={repeat} done={} gate_us={gate_us}", done.iter().filter(|finished| **finished).count());
        let ((counters, images, result), counts) = task.join().unwrap();
        println!("PERF_PNG {}", serde_json::json!({"case":case,"size":size,"repeat":repeat,
            "history_update":history_update,"scheduled":20,"generated":tickets.len(),"missed_source_slots":20 - tickets.len(),
            "png":counters,"observer_gate_us":gate_us,"worker_ok":result.is_ok()}));
        result.unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(counters.jobs_offered, 20); assert_eq!(counters.jobs_accepted, 20);
        assert_eq!(counters.new_images, 20); assert_eq!(counters.failed_jobs, 0);
        assert_eq!(counters.dropped_at_processing, 0); assert_eq!(counters.pending_at_exit, 0);
        assert_eq!(images.len(), 20 + size);
        for file in &files { assert!(images.iter().any(|image| &image.file == file)); }
        assert_eq!(measured(&counts, "png_source_age"), 0, "synthetic source age must never be reported as a real latency");
        // Preserve phase measurements without requiring a particular correction
        // decomposition, number of scans, writes or syncs.
        println!("PERF_LOOP,{case},{size},{repeat},wall_including_gate_us={},observer_gate_us={gate_us},queue_wait_including_gate_max_us={},queue_peak={},new_images={}",
            wall.elapsed().as_micros(), counters.queue_wait_max_us, counters.queue_peak, counters.new_images);
    });
    let summary = journal_owner.finish().unwrap();
    if case == "png_withdraw" {
        assert_eq!(summary.data_rows, size as u64);
        let mut rows = crate::package::revocation::rows::Rows::open(
            &f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri())).unwrap();
        for (index, file) in files.iter().enumerate() {
            let row = rows.next(&|| Ok(())).unwrap().unwrap();
            let expected = (index != 0).then(|| file.strip_prefix("raw/").unwrap());
            if row["file"].as_str() != expected {
                eprintln!("PERF_LAST phase=png_reference case={case} size={size} repeat={repeat} index={index} expected_present={} actual_present={} reason=reference_mismatch",
                    expected.is_some(), row["file"].is_string());
            }
            assert!(row["file"].as_str() == expected);
            if index == 0 { assert_eq!(row["kind"], "still_dropped"); }
        }
        assert!(rows.next(&|| Ok(())).unwrap().is_none());
    }
    assert!(!f.handle.0.worker.attempt_failed());
    let mut committed = crate::package::revocation::rows::Rows::open(&provenance).unwrap();
    let mut count = 0; while committed.next(&|| Ok(())).unwrap().is_some() { count += 1; }
    assert_eq!(count, size + 20, "every saved job must retain its complete provenance row");
}
