//! Real destination events -> RAM -> independent production PNG owner -> journal.
//! Synthetic admitted frames isolate this path; the WGC fixture covers OS intake.
use super::*;
use super::super::super::super::{gpu_completion, pipeline};

#[test]
#[ignore = "manual E5 event-driven GPU/PNG/journal burst matrix; full-resolution disk writes"]
fn e5_event_burst_twenty_real_png_worker_and_journal() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    for (width, height) in [(1920, 1080), (3000, 2000), (3840, 2160)] {
        let dispatcher = pipeline::Dispatcher::start([crate::protocol::MonitorId(1)].into_iter()).unwrap();
        let mut f = Fixture::sized("event-burst", width, height, true);
        f.route = Some(dispatcher.pipeline.register(crate::protocol::MonitorId(1)).unwrap());
        let completion = gpu_completion::Owner::new(dispatcher.pipeline.notifier());
        f.readbacks.completion = Some(completion.clone());
        f.session.connect_fixture_pipeline(dispatcher.pipeline.clone());
        let (_, _, empty_worker) = still_png::Worker::new(1);
        let worker = std::mem::replace(&mut f.worker, empty_worker);
        let root = f.root.clone();
        let journal_path = root.join("raw/stills.jsonl");
        let (ingress, journal) = worker.fixture_journal(journal_path.clone());
        let pipeline = dispatcher.pipeline.clone();
        let output_root = root.clone();
        let (done, result) = std::sync::mpsc::sync_channel(1);
        let writer = thread::spawn(move || {
            let session = WorkerSession::still_fixture(output_root.clone());
            session.connect_fixture_pipeline(pipeline);
            let layout = AttemptLayout::still_fixture(output_root);
            let (counters, _, outcome) = worker.run(&layout, ingress, &session);
            let _ = done.send((counters, outcome.map_err(|e| e.to_string())));
        });
        // Test-only safety: assertions must not unwind registered GPU HANDLEs.
        let mut guard = super::super::super::super::event_api_tests::ProbeGuard(true);
        eprintln!("PERF_LAST phase=burst_feed width={width}");
        let start = Instant::now();
        let deadline = start + Duration::from_secs(6);
        for id in 0..20u64 {
            let due = start + Duration::from_millis(id * 50);
            while Instant::now() < due {
                f.service(false);
                f.stills.advance_slots();
                let before = f.stills.finish_rows();
                f.stills.rows.advance(before);
                f.wait_until(due);
            }
            f.generate(id, true);
            // Use the real ordered row merger, not fixture serialization.
            let slot = f.stills.public.back_mut().expect("generated selected slot");
            slot.reservation = f.stills.rows.reserve_public(slot.at, slot.link.take());
            assert!(slot.reservation.is_some());
            f.stills.receipt = SessionTimeUs(f.expected[&id].event_time + 1);
            assert!(start.elapsed() < Duration::from_secs(1), "twenty-frame source exceeded one second");
        }
        eprintln!("PERF_LAST phase=burst_drain width={width}");
        while !f.stills.public.is_empty() || completion.has_pending() {
            assert!(Instant::now() < deadline, "event burst exceeded 1 second feed + 5 seconds drain");
            f.service(false);
            f.stills.advance_slots();
            let before = f.stills.finish_rows();
            f.stills.rows.advance(before);
            if !f.stills.public.is_empty() || completion.has_pending() { f.wait_until(deadline); }
        }
        let elapsed = start.elapsed();
        guard.0 = false;
        let expected = std::mem::take(&mut f.expected);
        assert_eq!(expected.len(), 20);
        assert!(f.stills.counters.ram_peak <= 20);
        drop(f); // closes the real PNG inbox AND producer lane before joining
        let (counters, outcome) = result.recv_timeout(Duration::from_secs(5)).expect("PNG worker did not close on sender disconnection");
        outcome.unwrap();
        writer.join().unwrap();
        journal.finish().unwrap();
        assert_eq!(counters.new_images, 20);
        assert_eq!(counters.pending_at_exit, 0);
        eprintln!("PERF_LAST phase=burst_validate width={width}");
        let mut seen = BTreeSet::new();
        for line in fs::read_to_string(&journal_path).unwrap().lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            if row["kind"] != "still" { continue; }
            let id = row["frame_obs_id"].as_u64().unwrap();
            assert!(seen.insert(id));
            let e = &expected[&id];
            assert_eq!(row["frame"]["id"]["sequence"].as_u64(), Some(id));
            assert_eq!(row["event_ref"]["stream"].as_str(), Some("input"));
            assert_eq!(row["frame"]["source_t_us"].as_i64(), Some(e.source));
            assert_eq!(row["source_t_us"].as_i64(), Some(e.source));
            assert_eq!(row["frame"]["recv_t_us"].as_i64(), Some(e.receipt));
            assert_eq!(row["trigger_t_us"].as_i64(), Some(e.event_time));
            assert_eq!(row["event_ref"]["seq"].as_u64(), Some(id + 1));
            let file = root.join("raw").join(row["file"].as_str().unwrap());
            let mut reader = png::Decoder::new(BufReader::new(fs::File::open(file).unwrap())).read_info().unwrap();
            let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut bytes).unwrap();
            assert_eq!((info.width, info.height), (width, height));
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.buffer_size(), (width * height * 4) as usize);
            for (pixel, actual) in bytes[..info.buffer_size()].chunks_exact(4).enumerate() {
                let mut v = (pixel as u32).wrapping_add((id as u32).wrapping_mul(0x9e3779b9));
                v = (v ^ (v >> 16)).wrapping_mul(0x7feb352d);
                v = (v ^ (v >> 15)).wrapping_mul(0x846ca68b);
                let [b, g, r, _] = (v ^ (v >> 16)).to_le_bytes();
                assert_eq!(actual, &[r, g, b, 255], "wrong pixels in event frame {id}");
            }
        }
        assert_eq!(seen, (0..20).collect());
        println!("E5 {width}x{height}: 20/20, original times and pixels, production PNG/journal, elapsed_ms={}", elapsed.as_millis());
        fs::remove_dir_all(root).unwrap();
    }
}
