//! Manual sustained-load measurement plus a zero-loss full-resolution burst gate.
use super::*;

fn collect(f: &mut Fixture, saved: &mut u64, dropped: &mut u64, latency: &mut u128) {
    f.stills.public.retain(|slot| {
        let State::Work(frame) = &slot.state else { return true; };
        let frame = &f.stills.copies[frame];
        let Some((outcome, withdrawn)) = frame.outcome() else { return true; };
        if withdrawn {
            eprintln!("PERF_LAST phase=png_collect expected=retained actual=withdrawn saved={saved} dropped={dropped}");
        }
        assert!(!withdrawn);
        let id = frame.metadata.id.sequence.0;
        let expected = f.expected.remove(&id).unwrap_or_else(|| {
            eprintln!("PERF_LAST phase=png_collect expected=one_terminal actual=unknown_or_duplicate id={id} saved={saved} dropped={dropped}");
            panic!("one terminal result per frame")
        });
        assert_eq!(frame.metadata.source_t_us.0, expected.source);
        assert_eq!(frame.metadata.recv_t_us.0, expected.receipt);
        match outcome {
            SlotOutcome::Saved { deduplicated: false, .. } => {
                *saved += 1;
                *latency = (*latency).max(f.origin.elapsed().as_micros().saturating_sub((expected.source - 100_000) as u128));
            }
            SlotOutcome::Dropped { .. } => *dropped += 1,
            _ => {
                eprintln!("PERF_LAST phase=png_collect expected=unique_or_dropped actual=other id={id} saved={saved} dropped={dropped}");
                panic!("unexpected stress outcome")
            }
        }
        false
    });
}

#[test]
#[ignore = "manual Windows GPU/PNG stress matrix; minutes, up to ~1 GiB RAM and substantial disk writes"]
fn large_frame_stress_matrix() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let seconds: u32 = std::env::var("SCREEN_FIX_STRESS_SECONDS").map(|s| s.parse().expect("integer seconds")).unwrap_or(10);
    assert!((1..=120).contains(&seconds), "duration must be 1..120 seconds per mode");
    let repeats: u32 = std::env::var("SCREEN_FIX_STRESS_REPEATS").map(|s| s.parse().expect("integer repeats")).unwrap_or(1);
    assert!((1..=5).contains(&repeats), "repeats must be 1..5");
    let report = std::env::temp_dir().join(format!("screen-fix-stress-{}-{}.csv", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let mut csv = fs::File::create(&report).unwrap();
    let header = "mode,base_fps,width,height,target_fps,scheduled,generated,missed_source_slots,saved,dropped,feed_seconds,drain_seconds,actual_source_fps,saved_total_fps,png_mib,write_mib_s,ram_peak,readbacks,readback_max_us,map_copy_max_us,save_latency_max_ms,repeat,queue_wait_max_us,processing_max_us,publication_age_max_us,processing_drops,failed_jobs,worker_steps,worker_step_total_us,worker_step_max_us,generate_total_us,generate_max_us,service_total_us,service_max_us";
    eprintln!("PERF_CSV_HEADER,case,size,repeat,phase,n,total_us,p50_us,p95_us,max_us");
    eprintln!("PERF_WORKLOAD,version=2,seconds={seconds},repeats={repeats},png_codec=native,publication_age=NA_no_session_clock");
    writeln!(csv, "{header}").unwrap();
    eprintln!("Stress CSV: {}\n{header}", report.file_name().unwrap().to_string_lossy());
    for repeat in 1..=repeats {
    for (width, height) in [(1920, 1080), (3000, 2000), (3840, 2160)] {
        for base_fps in [6u32, 20, 60] {
          for peak in [true, false] {
            // A fresh pipeline for each run: no queue or pacing state leaks from
            // the preceding sustained-load case into the isolated burst.
            let (fps, run_seconds, mode) = if peak { (20, 1, "peak") } else { (base_fps, seconds, "sustained") };
            eprintln!("Starting {mode} (base {base_fps} FPS): {width}x{height} @ {fps} FPS, {run_seconds}s; noisy unique images, normal PNG pacing");
            let mut f = Fixture::sized("stress", width, height, true);
            let (_, _, dummy) = still_png::Worker::new(1);
            let mut worker = std::mem::replace(&mut f.worker, dummy);
            // Mirror recording's one-slot progress channel. The fixture samples
            // submitted writes, not the number of timestamps left in the slot.
            #[cfg(feature = "dev-log")]
            let writes = {
                let (send, receive) = crate::platform::windows::pipeline::channel::channel_with_capacity(Default::default(), 1);
                worker.connect_writes(send);
                receive
            };
            let root = f.root.clone();
            let (mut saved, mut dropped, mut latency) = (0, 0, 0);
            let (mut generated, mut missed) = (0u64, 0u64);
            let scheduled = u64::from(run_seconds) * u64::from(fps);
            let (mut generate_total, mut generate_max, mut service_total, mut service_max) = (0u128, 0u128, 0u128, 0u128);
            let mut generation = Vec::with_capacity(scheduled as usize);
            let mut service = Vec::new();
            let mut pacing = Vec::new();
            let start = Instant::now();
            let (feed, drain, counters, steps, step_total, step_max, mut worker_samples) = thread::scope(|scope| {
                let (stop, receiver) = std::sync::mpsc::channel::<()>();
                let writer = scope.spawn(move || {
                    let layout = AttemptLayout::still_fixture(root.clone());
                    let session = WorkerSession::still_fixture(root);
                    let mut counters = PngCounters::default();
                    let mut samples = Vec::new();
                    let (mut steps, mut total, mut max) = (0u64, 0u128, 0u128);
                    #[cfg(feature = "dev-log")]
                    crate::platform::windows::video_diagnostics::fixture_begin_with_filter(true);
                    // Sender disconnection also ends the thread when the source panics.
                    while matches!(receiver.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                        let started = Instant::now();
                        worker.fixture_step(&layout, &session, &mut counters);
                        let elapsed = started.elapsed().as_micros();
                        samples.push(elapsed);
                        steps += 1; total += elapsed; max = max.max(elapsed);
                        thread::sleep(Duration::from_millis(1));
                    }
                    #[cfg(feature = "dev-log")]
                    {
                        // Export on the same thread, after the measured workload.
                        let case = format!("stress_png_{mode}_{width}x{height}");
                        let counts = crate::platform::windows::video_diagnostics::fixture_end(
                            &case, base_fps as usize, repeat as usize);
                        let count = |name: &str| counts.iter().find(|row| row.0 == name).map_or(0, |row| row.1);
                        let saved = counters.new_images as usize;
                        for phase in ["png_after_admit", "png_encode", "png_convert", "png_codec", "png_file_io",
                            "png_sync", "png_publish", "png_write"] {
                            assert_eq!(count(phase), saved, "{case} incomplete {phase}");
                        }
                        assert!(count("png_hash") >= saved);
                        for phase in ["png_rate_wait", "png_rate_late"] {
                            assert_eq!(count(phase), count("png_pending_rate"), "{case} incomplete {phase}");
                        }
                    }
                    (counters, steps, total, max, samples)
                });
                let mut next = 0u64;
                while start.elapsed() < Duration::from_secs(u64::from(run_seconds)) {
                    let started = Instant::now();
                    f.service(false);
                    let elapsed = started.elapsed().as_micros();
                    service.push(elapsed);
                    service_total += elapsed; service_max = service_max.max(elapsed);
                    collect(&mut f, &mut saved, &mut dropped, &mut latency);
                    let slot = (start.elapsed().as_secs_f64() * f64::from(fps)) as u64;
                    if slot >= scheduled { break; }
                    if slot >= next {
                        missed += slot - next;
                        let started = Instant::now();
                        f.generate(slot, true);
                        let elapsed = started.elapsed().as_micros();
                        generation.push(elapsed);
                        generate_total += elapsed; generate_max = generate_max.max(elapsed);
                        if peak {
                            let elapsed = start.elapsed();
                            if elapsed >= Duration::from_secs(1) {
                                eprintln!("PERF_LAST phase=png_generate mode={mode} size={width}x{height} base_fps={base_fps} repeat={repeat} expected_us_lt=1000000 actual_us={} generated_before={generated} missed={missed} pending={}", elapsed.as_micros(), f.expected.len());
                            }
                            assert!(elapsed < Duration::from_secs(1),
                                "peak generation exceeded one second; {}", f.root.file_name().unwrap().to_string_lossy());
                        }
                        generated += 1;
                        next = slot + 1;
                    } else {
                        let pause = Instant::now();
                        thread::sleep(Duration::from_millis(1));
                        pacing.push(pause.elapsed().as_micros());
                    }
                }
                missed += scheduled - next;
                let feed = start.elapsed();
                let drain_start = Instant::now();
                // Peak source window is [start, start+1s); its write deadline is
                // start+6s, never five seconds after an accidentally slow feed.
                let deadline = if peak { start + Duration::from_secs(6) }
                    else { drain_start + Duration::from_secs(120) };
                while !f.stills.public.is_empty() {
                    let started = Instant::now();
                    f.service(false);
                    let elapsed = started.elapsed().as_micros();
                    service.push(elapsed);
                    service_total += elapsed; service_max = service_max.max(elapsed);
                    collect(&mut f, &mut saved, &mut dropped, &mut latency);
                    if Instant::now() >= deadline {
                        let elapsed = start.elapsed();
                        let pending = f.stills.public.len();
                        eprintln!("PERF_LAST phase=png_deadline mode={mode} size={width}x{height} base_fps={base_fps} repeat={repeat} expected_pending=0 pending={pending} generated={generated} saved={saved} dropped={dropped} missed={missed} elapsed_us={} service_max_us={service_max}", elapsed.as_micros());
                        drop(stop);
                        // The current encode can finish after the deadline.
                        let (c, steps, total, max, _) = writer.join().expect("PNG worker panicked");
                        panic!("{mode} {width}x{height} base_fps={base_fps} deadline at {elapsed:?}: \
                            generated={generated} saved={saved} dropped={dropped} pending={pending} \
                            feed={feed:?} service_max_us={service_max} max_saved_latency_us={latency}; \
                            after join elapsed={:?} new={} failed={} processing_drops={} queue_max_us={} \
                            processing_max_us={} steps={steps} worker_us={total} step_max_us={max}; {}",
                            start.elapsed(), c.new_images, c.failed_jobs, c.dropped_at_processing,
                            c.queue_wait_max_us, c.processing_max_us, f.root.file_name().unwrap().to_string_lossy());
                    }
                    let pause = Instant::now();
                    thread::sleep(Duration::from_millis(1));
                    pacing.push(pause.elapsed().as_micros());
                }
                drop(stop);
                let drain = drain_start.elapsed();
                // The worker prints its CSV on stdout after stop. Keep stderr
                // outside that interval when the runner merges both streams.
                let (counters, steps, total, max, samples) = writer.join().expect("PNG worker panicked");
                eprintln!("PERF_LAST phase=png_drained mode={mode} size={width}x{height} base_fps={base_fps} repeat={repeat} generated={generated} saved={saved} dropped={dropped} missed={missed}");
                (feed, drain, counters, steps, total, max, samples)
            });
            let key = format!("stress_{mode}_{width}x{height},{base_fps},{repeat}");
            let mut rows = 0;
            let mut observations = 0;
            for (phase, values) in [("generate", &mut generation), ("service", &mut service),
                ("worker_step", &mut worker_samples), ("harness_sleep", &mut pacing)] {
                if values.is_empty() {
                    eprintln!("PERF_NA,{key},{phase},no_observations");
                    continue;
                }
                observations += values.len();
                rows += 1;
                eprintln!("PERF_CSV,{key},{phase},{}", crate::platform::windows::fixture_distribution(values));
            }
            eprintln!("PERF_METRICS_END,{key},total_rows={rows},phase_rows=0,samples={observations}");
            eprintln!("PERF_LAST phase=png_verify mode={mode} size={width}x{height} base_fps={base_fps} repeat={repeat} expected_slots={scheduled} generated={generated} missed={missed} saved={saved} dropped={dropped} expected_pending=0 pending={} expected_failed=0 failed={} actual_new={} feed_drain_us={} peak_budget_us={}",
                f.expected.len(), counters.failed_jobs, counters.new_images, (feed + drain).as_micros(), if peak { "6000000" } else { "NA" });
            assert_eq!(generated + missed, scheduled);
            assert_eq!(saved + dropped, generated);
            assert_eq!(counters.new_images, saved);
            assert_eq!(counters.failed_jobs, 0, "PNG IO/encoding failed");
            assert!(f.expected.is_empty(), "every generated frame needs a terminal result");
            assert!(saved > 0, "no PNG output at all");
            let files: Vec<_> = fs::read_dir(f.root.join("raw/images")).unwrap().map(Result::unwrap).collect();
            assert_eq!(files.len() as u64, saved);
            let bytes: u64 = files.iter().map(|p| p.metadata().unwrap().len()).sum();
            #[cfg(feature = "dev-log")]
            {
                let counts = writes.counts();
                let buffer = crate::platform::windows::still_png::PNG_WRITE_BUFFER;
                let calls = counts.submitted;
                assert_eq!(counts.disconnected, 0);
                assert!(calls >= saved && calls <= bytes);
                eprintln!("PERF_COUNTS,{key},buffer_bytes={buffer},files={saved},file_bytes={bytes},positive_writes={calls}");
            }
            let (readbacks, readback_us, map_us) = f.budget.statistics();
            let total = feed.as_secs_f64() + drain.as_secs_f64();
            let line = format!("{mode},{base_fps},{width},{height},{fps},{scheduled},{generated},{missed},{saved},{dropped},{:.3},{:.3},{:.2},{:.2},{:.2},{:.2},{},{readbacks},{readback_us},{map_us},{:.2}",
                feed.as_secs_f64(), drain.as_secs_f64(), generated as f64 / feed.as_secs_f64(), saved as f64 / total,
                bytes as f64 / 1048576.0, bytes as f64 / 1048576.0 / total, f.stills.counters.ram_peak, latency as f64 / 1000.0);
            // queue_wait is observed job age, publication_age is source age;
            // neither is an exclusive CPU stage. Worker steps include idle polls.
            // No session clock is configured here: source age is unavailable, not zero.
            let line = format!("{line},{repeat},{},{},{},{},{},{steps},{step_total},{step_max},{generate_total},{generate_max},{service_total},{service_max}",
                counters.queue_wait_max_us, counters.processing_max_us, "NA",
                counters.dropped_at_processing, counters.failed_jobs);
            eprintln!("{line}");
            writeln!(csv, "{line}").unwrap();
            csv.sync_all().unwrap();
            if peak {
                assert_eq!(generated, 20, "peak source failed to supply 20 frames in its one-second window");
                assert_eq!(missed, 0, "peak source missed scheduled frames");
                assert_eq!(dropped, 0, "isolated peak lost selected frames");
                assert_eq!(saved, 20, "all 20 peak frames must be written");
                assert!(f.expected.is_empty(), "peak frame has no terminal result");
                assert!(feed + drain <= Duration::from_secs(6), "peak exceeded its 1+5 second budget");
            }
            let root = f.root.clone();
            drop(f);
            fs::remove_dir_all(root).unwrap();
          }
        }
    }
    }
    eprintln!("Stress complete; CSV retained: {}", report.file_name().unwrap().to_string_lossy());
}
