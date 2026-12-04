//! Exercises the live owners with the real evidence journal and disk history.
use super::*;
use crate::{capture::frame::{ApprovalGeneration, CaptureColor, FrameExtent, FrameMetadata, MonitorGeometry},
    package::revocation::{journal::Owner as Journal, raw::{Capture, Read, Source}, timeline::Bounds},
    protocol::{CaptureEpoch, ClockOrigin, FrameId, FrameSequence, GeometryEpoch, GeometryId, MonitorId,
        PhysicalRect, QpcFrequency, QpcTick, UncertaintyUs, WindowId, ipc::ProcessInstance}};
use super::super::{controller::Receipt, context::identity::WindowProcess};
use std::num::{NonZeroU32, NonZeroU64};

struct Fixture { root: PathBuf, journal: Option<Journal<Raw>>, handle: Handle, policy: FramePolicy, receipt: Receipt, disk_gate: Arc<Mutex<()>> }
impl Fixture {
    fn new() -> Self { Self::with_start(true) }
    fn with_start(started: bool) -> Self {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("screen-fix-live-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap(); fs::create_dir(root.join("raw")).unwrap();
        let journal = Journal::<Raw>::start(root.join("raw/evidence.jsonl"), |_| {}).unwrap();
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        let receipt = Receipt { clock, qpc: QpcTick(0), tick_anchor: None,
            boundary: AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) } };
        let worker = WorkerSession::still_fixture(root.clone());
        if started { worker.fixture_boundary(receipt, false); worker.fixture_repair_disk(); }
        let handle = Handle::create(&root, &worker, journal.recorder()).unwrap();
        let policy = FramePolicy::with_evidence(worker.pipeline_notify(), Capture { clock, recorder: journal.recorder() });
        assert!(policy.attach_live(handle.clone()));
        if started { handle.epoch(receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap(); }
        Self { root, journal: Some(journal), handle, policy, receipt, disk_gate: Arc::new(Mutex::new(())) }
    }
    fn read(&self, before: i64, after: i64, allowed: bool) {
        let _disk = self.disk_gate.lock().unwrap();
        let window = allowed.then_some(WindowProcess { window: WindowId(1),
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 }, thread: NonZeroU32::MIN });
        self.policy.publish_observed_for_source(window, Read { clock: self.receipt.clock, before: QpcTick(before), after: QpcTick(after) },
            self.receipt.boundary, false, self.policy.event_revision(), self.handle.0.worker.active_source(AdmissionEpoch(1)));
    }
    fn event(&self, source: i64, received: i64) {
        Capture { clock: self.receipt.clock, recorder: self.journal.as_ref().unwrap().recorder() }.append(QpcTick(received),
            Source::Transition { foreground: true, source_tick: None, anchor: None, bounds: Some((QpcTick(source), QpcTick(source))) });
        self.policy.foreground_unavailable();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(journal) = self.journal.take() { let _ = journal.seal(); }
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn frame(sequence: u64, source: i64) -> FrameMetadata {
    FrameMetadata { id: FrameId { monitor: MonitorId(1), epoch: CaptureEpoch(1), sequence: FrameSequence(sequence) },
        geometry: MonitorGeometry { id: GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) },
            bounds: PhysicalRect::new(0, 0, 320, 240).unwrap(), dpi_x: None, dpi_y: None },
        admission: AdmissionEpoch(1), approval_generation: ApprovalGeneration(1), coverage: None,
        source_t_us: SessionTimeUs(source), recv_t_us: SessionTimeUs(source + 1), source_uncertainty_us: Some(UncertaintyUs(0)),
        color: CaptureColor::Sdr, extent: FrameExtent::new(320, 240).unwrap() }
}
#[test]
fn old_queued_source_is_checked_and_cannot_reappear_after_reopening() {
    let f = Fixture::new();
    f.read(0, 0, true); f.event(120, 250); f.read(260, 260, false); f.read(310, 310, true); f.read(311, 311, true);
    assert!(f.policy.current_source(AdmissionEpoch(1), Bounds::new(SessionTimeUs(320), SessionTimeUs(320)).unwrap()).unwrap());
    assert!(!f.policy.current_source(AdmissionEpoch(1), Bounds::new(SessionTimeUs(150), SessionTimeUs(150)).unwrap()).unwrap());
    // Neither source has ever belonged to a registered bundle or a PNG file.
    let good = frame(1, 100); let bad = frame(2, 150);
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &good).unwrap(), Some(true));
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &bad).unwrap(), Some(false));
    assert!(f.handle.image_withdrawn(bad.id).unwrap());
    assert!(!f.handle.image_withdrawn(good.id).unwrap());
    let revision = f.handle.capture_revision();
    f.read(400, 400, true);
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &bad).unwrap(), Some(false));
    assert_eq!(f.handle.capture_revision(), revision, "repeated withdrawal is idempotent");
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &good).unwrap(), Some(true));
}
#[test]
fn semantic_revision_keeps_raw_reads_and_marks_unknown_or_overlapping_reads() {
    let f = Fixture::new();
    f.read(0, 0, true);
    let initial = f.policy.repair_revision();
    f.read(10, 11, true); f.read(20, 21, true);
    assert_eq!(f.policy.repair_revision(), initial);
    f.read(30, 31, false);
    let unknown = f.policy.repair_revision(); assert!(unknown > initial);
    f.read(40, 41, false); assert_eq!(f.policy.repair_revision(), unknown);
    f.read(40, 42, false); assert!(f.policy.repair_revision() > unknown, "overlap cannot be ignored");
    let prefix = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let normalized = prefix.normalize(f.receipt.clock, &f.root.join("normalized"), || Ok(())).unwrap();
    assert_eq!(normalized.sources_checked(&f.root.join("normalized-source"), &|| Ok(())).unwrap().revision(), 6, "stable reads remain available to a delayed event");
    f.event(15, 50); let event = f.policy.repair_revision();
    f.read(60, 60, true); assert!(f.policy.repair_revision() > event);
    let snapshot = f.handle.snapshot(false).unwrap();
    let mut history = snapshot.history(&f.handle, AdmissionEpoch(1), SessionTimeUs(100), &snapshot.directory.join("test")).unwrap();
    assert!(!history.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds::new(SessionTimeUs(35), SessionTimeUs(35)).unwrap(), &|| Ok(())).unwrap());
}
#[test]
fn stop_transfers_png_work_without_marking_an_unexamined_source() {
    let f = Fixture::new(); f.read(0, 0, true);
    let snapshot = f.handle.snapshot(true).unwrap();
    let directory = snapshot.directory.clone();
    let stop = Receipt { qpc: QpcTick(1000), boundary: AdmissionBoundary { time: SessionTimeUs(1000), qpc: QpcTick(1000), ..f.receipt.boundary }, ..f.receipt };
    // The boundary fixture does not latch the request observed by live PNG work.
    f.handle.0.worker.request_stop();
    assert!(f.handle.0.worker.stop_requested());
    f.handle.0.worker.fixture_stop(stop);
    assert_eq!(snapshot.history(&f.handle, AdmissionEpoch(1), SessionTimeUs(100), &directory.join("interrupted")).err().unwrap().kind(), io::ErrorKind::Interrupted);
    assert_eq!(f.handle.correct_images(&mut Vec::new()).unwrap(), ImageCorrection::Stopped);
    let source = frame(1, 50);
    assert_eq!(f.handle.image_permission(&source).unwrap(), Permission::Decided(false));
    assert!(!f.handle.image_withdrawn(source.id).unwrap());
    assert!(!f.handle.0.worker.attempt_failed());
    drop(snapshot);
    assert!(directory.exists(), "Stop leaves sort cleanup to the final owner");
}

/// Invoked by the existing isolated native codec qualification at both rates.
/// Each correction uses the actual CURRENT version, never the original MP4.
pub(in crate::platform::windows) fn native_transactions(original: &Path, fps: u32,
    verify: impl Fn(&Path, &[(usize, i64)])) {
    use crate::{package::{ArtifactKind, metadata::{SegmentSummary, SegmentEncoding, VideoCapacity, Geometry},
        revocation::rows::{Rows, Writer}}, protocol::SegmentId};
    use super::super::slots::{Row, Slot, Source as FrameSource};
    let f = Fixture::new(); f.read(0, 0, true); f.read(1, 1, true);
    let (stop, receive) = std::sync::mpsc::channel();
    let worker = f.handle.0.worker.clone();
    let disk_gate = f.disk_gate.clone();
    let heartbeat = std::thread::spawn(move || {
        while receive.recv_timeout(Duration::from_millis(100)).is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout) {
            let _disk = disk_gate.lock().unwrap();
            worker.fixture_repair_disk();
        }
    });
    struct Heartbeat(Option<std::sync::mpsc::Sender<()>>, Option<thread::JoinHandle<()>>);
    impl Drop for Heartbeat {
        fn drop(&mut self) { self.0.take(); if let Some(thread) = self.1.take() { let _ = thread.join(); } }
    }
    let _heartbeat = Heartbeat(Some(stop), Some(heartbeat));
    let base = 100_000_i64;
    let time = |i: usize| i as i64 * 10_000_000 / i64::from(fps);
    let mut index = Vec::new();
    for i in 0..8 {
        let metadata = frame(i as u64 + 1, base + time(i) / 10);
        let slot = Slot { index: i as u64, start: metadata.source_t_us, end: SessionTimeUs(base + time(i+1) / 10) };
        let mut row = Row::pending(MonitorId(1), AdmissionEpoch(1), slot, slot.end, slot.end,
            Some(FrameSource { metadata: &metadata, change: Some(1.0), repeated: false }), Some(false));
        row.decision_grace_us = Some(0);
        row.verified(SegmentId(1), i as u64, time(i), time(i+1)-time(i));
        index.push(row);
    }
    let summary = SegmentSummary { monitor: MonitorId(1), segment: SegmentId(1), frame_count: 8,
        common_start_us: SessionTimeUs(base), local_end_100ns: time(8), published_bytes: Some(fs::metadata(original).unwrap().len()),
        encoding: Some(SegmentEncoding { admission_epoch: AdmissionEpoch(1), first_frame: frame(1,base).id,
            first_geometry: GeometryEpoch(1), fps, software: true, configured_peak_bitrate: 1_000_000,
            configured_mean_bitrate: 1_000_000, capacity: VideoCapacity { segment_pictures: 8, staged_slots: 16 },
            slot_decision_grace_us: 0, rejected_encoders: Vec::new() }),
        geometry: Geometry { display_id: "live-fixture".into(), desktop_rect: [0,0,320,240], source_size: [320,240],
            video_size: [320,240], content_rect: None, video_scale: None } };
    let media = f.root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(1) }.relative_uri());
    fs::create_dir_all(media.parent().unwrap()).unwrap(); fs::copy(original, &media).unwrap();
    let frames_path = f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
    let mut writer = Writer::create(&frames_path).unwrap();
    for (i,row) in index.iter().enumerate() {
        let mut value = serde_json::to_value(row).unwrap(); value["seq"] = (i as u64+1).into(); value["recv_t_us"] = row.receipt.0.into();
        writer.row(&value).unwrap();
    }
    writer.finish(&|| Ok(())).unwrap();
    f.handle.register_video(&summary, &index, 0).unwrap();
    assert!(!media.exists(), "verified capture relinquishes its file");
    let bundle = f.root.join("live_repair/bundles/1-1");
    let initial: serde_json::Value = read_json(&bundle.join("CURRENT.json")).unwrap();
    let mut video: Vec<MonitorVideo> = vec![serde_json::from_value(initial["video"].clone()).unwrap()];
    let mut last_version = 0;
    for forbidden in [3_usize, 5] {
        f.handle.0.worker.fixture_repair_disk();
        // The rejected interval lies strictly inside one display sample.
        let begin = base + time(forbidden)/10 + 2_000;
        let reopen = base + time(forbidden+1)/10 - 2_000;
        f.event(begin, base + time(8)/10 + forbidden as i64);
        f.read(begin+1, begin+1, false);
        f.read(reopen, reopen, true); f.read(reopen+1, reopen+1, true);
        let snapshot = f.handle.snapshot(false).unwrap();
        let generation = f.handle.0.registration.lock().unwrap().generation;
        assert!(!bundles::process(&f.handle, &snapshot, generation).unwrap().pending());
        let current: serde_json::Value = read_json(&bundle.join("CURRENT.json")).unwrap();
        let version = current["version"].as_u64().unwrap();
        assert!(version > last_version);
        assert!(!bundle.join(last_version.to_string()).exists(), "sensitive predecessor is physically removed while recording");
        last_version = version;
        let current_root = bundle.join(version.to_string());
        let current_video: MonitorVideo = serde_json::from_value(current["video"].clone()).unwrap();
        let mut rows = Rows::open(&current_root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap();
        let mut retained = std::collections::BTreeMap::<SegmentId,Vec<(usize,i64)>>::new();
        let mut originals = Vec::new();
        while let Some(row) = rows.next(&|| Ok(())).unwrap() {
            if row["encoded"] == false { continue; }
            let id: FrameId = serde_json::from_value(row["frame_id"].clone()).unwrap();
            let source = id.sequence.0 as usize - 1;
            assert_eq!(row["source_t_us"].as_i64().unwrap(), base + time(source)/10);
            originals.push(source);
            retained.entry(serde_json::from_value(row["segment"].clone()).unwrap()).or_default()
                .push((source, row["pts_100ns"].as_i64().unwrap()));
        }
        assert_eq!(originals, if forbidden == 3 { vec![0,1,2,4,5,6,7] } else { vec![0,1,2,4,6,7] });
        for segment in &current_video.segments {
            let path = current_root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: segment.segment }.relative_uri());
            verify(&path, retained.get(&segment.segment).unwrap());
        }
        // Rechecking identical evidence must not produce another codec version.
        assert!(!bundles::process(&f.handle, &snapshot, generation).unwrap().pending());
        let unchanged: serde_json::Value = read_json(&bundle.join("CURRENT.json")).unwrap();
        assert_eq!(unchanged["version"], current["version"]);
    }
    let mut streams = std::collections::BTreeMap::new();
    streams.insert(StreamId::Frames, StreamSummary { rows: 8, data_rows: 8, offered: 8,
        last_receipt: Some(index.last().unwrap().receipt), last_data_receipt: Some(index.last().unwrap().receipt), ..Default::default() });
    bundles::install(&f.handle, &mut video, &mut streams).unwrap();
    assert!(!f.root.join("live_repair/bundles").exists());
    assert_eq!(video[0].encoded, 6);
    let mut rows = Rows::open(&frames_path).unwrap();
    let mut seen = 0;
    while let Some(row) = rows.next(&|| Ok(())).unwrap() {
        seen += 1; assert_eq!(row["seq"], seen);
        if row["encoded"] == false { continue; }
        let segment: SegmentId = serde_json::from_value(row["segment"].clone()).unwrap();
        assert!(video[0].segments.iter().any(|entry| entry.segment == segment));
        assert!(f.root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment }.relative_uri()).is_file());
    }
    assert_eq!(seen, 8);
}

#[test]
fn touching_read_brackets_do_not_create_a_false_fast_source_proof() {
    let f = Fixture::new(); f.read(0,0,true); f.event(100,100);
    f.read(100,101,true);
    let bounds = Bounds::new(SessionTimeUs(102), SessionTimeUs(102)).unwrap();
    assert!(!f.policy.current_source(AdmissionEpoch(1), bounds).unwrap());
    let snapshot = f.handle.snapshot(false).unwrap();
    let mut history = snapshot.history(&f.handle, AdmissionEpoch(1), SessionTimeUs(200), &snapshot.directory.join("touching")).unwrap();
    assert!(!history.permits_capture(1, SelectedSourceKind::Ordinary, bounds, &|| Ok(())).unwrap());
    f.read(101,102,true);
    assert!(!f.policy.current_source(AdmissionEpoch(1), bounds).unwrap(), "equality is not strict separation");
    f.read(103,104,true);
    assert!(f.policy.current_source(AdmissionEpoch(1), Bounds::new(SessionTimeUs(105), SessionTimeUs(105)).unwrap()).unwrap());
}

#[test]
fn png_live_removal_preserves_shared_digest_and_never_resurrects_withdrawn_occurrences() {
    use crate::package::metadata::ImageFile;
    use crate::package::revocation::rows::Writer;
    let f = Fixture::new();
    f.read(0,0,true); f.event(120,250); f.read(260,260,false); f.read(310,310,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let shared = format!("raw/images/{}.png", "a".repeat(64));
    let revoked = format!("raw/images/{}.png", "b".repeat(64));
    for path in [&shared,&revoked] { fs::write(f.root.join(path), b"fixture image bytes").unwrap(); }
    let mut images = [&shared,&revoked].into_iter().map(|file| ImageFile { file: file.clone(), bytes: 19, width: 320, height: 240 }).collect::<Vec<_>>();
    let mut writer = Writer::create(&f.root.join("raw/image_provenance.jsonl")).unwrap();
    for (id,source,file) in [(1,100,&shared),(2,150,&shared),(3,150,&revoked)] {
        writer.row(&serde_json::json!({"seq":id,"file":file,"capture_source":"ordinary","frame_id":frame(id,source).id,
            "admission_epoch":1,"source_t_us":source,"source_uncertainty_us":0,"approval_generation":1,"published":true})).unwrap();
    }
    writer.finish(&|| Ok(())).unwrap();
    assert_eq!(f.handle.correct_images(&mut images).unwrap(), ImageCorrection::Complete);
    assert!(f.root.join(&shared).is_file()); assert!(!f.root.join(&revoked).exists());
    assert_eq!(images.len(),1); assert_eq!(images[0].file,shared);
    assert!(!f.handle.image_withdrawn(frame(1,100).id).unwrap());
    assert!(f.handle.image_withdrawn(frame(2,150).id).unwrap());
    assert!(f.handle.image_withdrawn(frame(3,150).id).unwrap());
    f.read(400,400,true);
    assert_eq!(f.handle.correct_images(&mut images).unwrap(), ImageCorrection::Complete);
    assert!(f.root.join(&shared).exists()); assert!(!f.root.join(&revoked).exists());
    assert_eq!(images.len(),1);
}

#[test]
fn actual_owner_thread_closes_registration_and_joins_before_installation() {
    use crate::package::{ArtifactKind, revocation::rows::Writer};
    let f = Fixture::new();
    let root = f.root.join("thread-owner"); fs::create_dir(&root).unwrap(); fs::create_dir(root.join("raw")).unwrap();
    let policy = FramePolicy::default();
    let mut owner = Owner::start(&root, &f.handle.0.worker, f.journal.as_ref().unwrap().recorder(), policy.clone()).unwrap();
    let handle = owner.handle(); assert!(policy.attach_live(handle.clone()));
    handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap();
    Writer::create(&root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap().finish(&|| Ok(())).unwrap();
    f.handle.0.worker.fixture_repair_ready(); f.handle.0.worker.begin_repair().unwrap();
    let mut streams = std::collections::BTreeMap::new(); streams.insert(StreamId::Frames, StreamSummary::default());
    owner.finish(&mut [], &mut streams).unwrap();
    assert!(owner.join.is_none());
    assert!(handle.0.registration.lock().unwrap().closed);
    assert!(handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(1))).is_err());
    assert!(!root.join("live_repair/bundles").exists());
    assert!(!f.handle.0.worker.attempt_failed());
}

#[test]
fn png_owner_waits_for_admission_then_corrects_and_can_cancel_before_start() {
    use crate::package::{ArtifactKind, journal::{JournalLimits, JournalOwner}, metadata::AttemptLayout};
    use super::super::{pipeline::Dispatcher, still_png};
    use std::sync::mpsc::sync_channel;

    for cancel in [false, true] {
        let f = Fixture::with_start(false);
        let dispatcher = Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
        f.handle.0.worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
        let layout = AttemptLayout::still_fixture(f.root.clone());
        let (journal, journal_owner) = JournalOwner::spawn(StreamId::Stills,
            f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri()),
            JournalLimits::for_stream(StreamId::Stills), |_| {}).unwrap();
        let (png, lanes, mut worker) = still_png::Worker::new(1);
        worker.attach_live(f.policy.clone());
        let (entered, iterations) = sync_channel(0);
        let (resume, next) = sync_channel(0);
        worker.fixture_iteration(entered, next);
        thread::scope(|scope| {
            // Endpoints are scoped here so a failed assertion releases the
            // real drain before scoped-thread joining, including its test gate.
            let (png, lanes, resume, iterations) = (png, lanes, resume, iterations);
            let session = &f.handle.0.worker;
            let task = scope.spawn(move || worker.run(&layout, journal, session));
            iterations.recv_timeout(Duration::from_secs(8)).expect("PNG must service Starting without a repair fault");
            assert!(!session.started());
            assert!(!session.stop_requested());
            assert!(!session.attempt_failed());
            assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), 0);
            if cancel {
                session.request_stop();
                assert!(session.stop_requested());
            } else {
                // Seed a recorded occurrence while the PNG owner is held at
                // the test seam, then use the real control notification path.
                fs::create_dir(f.root.join("raw/images")).unwrap();
                let file = format!("raw/images/{}.png", "d".repeat(64));
                fs::write(f.root.join(&file), b"forbidden fixture image").unwrap();
                session.fixture_boundary(f.receipt, false);
                session.fixture_repair_disk();
                f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap();
                f.read(0, 0, true); f.event(120, 250); f.read(260, 260, false);
                fs::write(f.root.join("raw/image_provenance.jsonl"), serde_json::json!({
                    "seq":1,"file":file,"capture_source":"ordinary","frame_id":frame(1,150).id,
                    "admission_epoch":1,"source_t_us":150,"source_uncertainty_us":0,
                    "approval_generation":1,"published":true
                }).to_string()+"\n").unwrap();
                assert!(session.started());
            }
            resume.send(()).unwrap();
            iterations.recv_timeout(Duration::from_secs(8)).expect("PNG must service the control transition");
            if cancel {
                assert!(!session.started());
                assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), 0);
            } else {
                assert!(!f.root.join(format!("raw/images/{}.png", "d".repeat(64))).exists());
                assert!(f.handle.image_withdrawn(frame(1,150).id).unwrap());
                assert!(f.handle.0.snapshot_number.load(Ordering::Acquire) > 0);
            }
            assert!(!session.attempt_failed());
            drop(png); drop(lanes); drop(resume); drop(iterations);
            let (counters, images, result) = task.join().expect("PNG owner must join");
            result.unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(counters.jobs_offered, 0);
            assert!(images.is_empty());
        });
        journal_owner.finish().unwrap();
        assert!(!f.handle.0.worker.attempt_failed());
        assert_eq!(f.handle.0.worker.stop_requested(), cancel);
    }
}

#[test]
fn proof_fences_preserve_strict_png_and_closed_epoch_boundaries() {
    let t = SessionTimeUs;
    assert!(WaitFor::image(t(100), t(100), None).unwrap().pending());
    assert!(!WaitFor::image(t(100), t(101), None).unwrap().pending());
    assert!(!WaitFor::time(t(100), t(100), None).pending());
    assert_eq!(WaitFor::image(t(100), t(90), Some(t(95))).unwrap().fence, Some(t(95)));
    assert!(!WaitFor::image(t(i64::MAX), t(95), Some(t(95))).unwrap().pending());
    let mut combined = WaitFor::epoch();
    combined.merge(WaitFor::time(t(200), t(100), None));
    combined.merge(WaitFor::time(t(150), t(100), None));
    assert!(combined.epoch_registration);
    assert_eq!(combined.fence, Some(t(150)));
    let f = Fixture::new();
    assert_eq!(f.handle.deadline(WaitFor::epoch()).unwrap(), None);
    let due = f.handle.deadline(WaitFor::time(t(1), t(0), None)).unwrap().unwrap();
    assert!(due <= Instant::now(), "already reached QPC fence requires no fresh event");
}

#[test]
fn real_png_pending_proof_retries_only_after_epoch_change_and_never_tombstones_on_stop() {
    use super::super::{readback::fixture_pixels, still_png::{Worker, Priority, Outcome, Dropped}};
    use crate::package::metadata::{AttemptLayout, PngCounters};
    for stop in [false, true] {
        let f = Fixture::new();
        let layout = AttemptLayout::still_fixture(f.root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        worker.attach_live(f.policy.clone());
        let mut pixels = fixture_pixels(1);
        pixels.metadata.admission = AdmissionEpoch(2);
        pixels.metadata.source_t_us = SessionTimeUs(150);
        pixels.metadata.recv_t_us = SessionTimeUs(151);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        let id = pixels.metadata.id;
        let ticket = inbox.request(pixels, Priority::BeforeSeen, true, None).unwrap();
        let mut counters = PngCounters::default();
        worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        assert_eq!(snapshots, 1);
        assert!(ticket.poll().is_none());
        for _ in 0..3 {
            // Promotion delivers a real queue wake, but changes no proof input.
            ticket.promote(Priority::BeforeSeen, true, None);
            worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
            assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), snapshots);
            assert!(ticket.poll().is_none());
        }
        if stop { f.handle.0.worker.request_stop(); }
        else {
            let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
            f.handle.epoch(opening, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap();
        }
        worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
        assert!(matches!(ticket.poll(), Some(Outcome::Dropped(Dropped::ApprovalSuppressed))));
        assert_eq!(f.handle.image_withdrawn(id).unwrap(), !stop);
        assert_eq!(counters.new_images, 0);
        assert!(!f.handle.0.worker.attempt_failed());
    }
}

#[test]
fn png_owner_waits_for_missing_epoch_without_rebuilding_on_input_wakes() {
    use crate::package::{ArtifactKind, journal::{JournalLimits, JournalOwner}, metadata::AttemptLayout};
    use super::super::{pipeline::{Dispatcher, Event}, still_png};
    use std::sync::mpsc::sync_channel;
    let f = Fixture::new();
    let dispatcher = Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
    f.handle.0.worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
    let layout = AttemptLayout::still_fixture(f.root.clone());
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let file = format!("raw/images/{}.png", "e".repeat(64));
    fs::write(f.root.join(&file), b"pending epoch image").unwrap();
    fs::write(f.root.join("raw/image_provenance.jsonl"), serde_json::json!({
        "seq":1,"file":file,"capture_source":"ordinary","frame_id":frame(1,150).id,
        "admission_epoch":2,"source_t_us":150,"source_uncertainty_us":0,
        "approval_generation":1,"published":true
    }).to_string()+"\n").unwrap();
    let (journal, journal_owner) = JournalOwner::spawn(StreamId::Stills,
        f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri()),
        JournalLimits::for_stream(StreamId::Stills), |_| {}).unwrap();
    let (png, lanes, mut worker) = still_png::Worker::new(1);
    worker.attach_live(f.policy.clone());
    let (entered, iterations) = sync_channel(0);
    let (resume, next) = sync_channel(0);
    worker.fixture_iteration(entered, next);
    thread::scope(|scope| {
        let (png, lanes, resume, iterations) = (png, lanes, resume, iterations);
        let session = &f.handle.0.worker;
        let task = scope.spawn(move || worker.run(&layout, journal, session));
        iterations.recv_timeout(Duration::from_secs(8)).unwrap();
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        assert_eq!(snapshots, 1);
        assert!(f.root.join(&file).exists());
        for _ in 0..2 {
            session.fixture_repair_disk();
            session.pipeline_notify().publish(Event::Input);
            resume.send(()).unwrap();
            iterations.recv_timeout(Duration::from_secs(8)).unwrap();
            assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), snapshots,
                "Input and healthy disk notifications cannot rerun an unchanged pending proof");
        }
        // Epoch publication alone, without a new PNG or policy event, must
        // release correction. The image lies outside this closed domain.
        f.handle.epoch(AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary },
            SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap();
        resume.send(()).unwrap();
        iterations.recv_timeout(Duration::from_secs(8)).unwrap();
        assert!(!f.root.join(&file).exists());
        assert!(f.handle.image_withdrawn(frame(1,150).id).unwrap());
        assert!(f.handle.0.snapshot_number.load(Ordering::Acquire) > snapshots);
        drop(png); drop(lanes); drop(resume); drop(iterations);
        let (_, _, result) = task.join().unwrap();
        result.unwrap_or_else(|error| panic!("{error}"));
    });
    journal_owner.finish().unwrap();
    assert!(!f.handle.0.worker.attempt_failed());
}

#[test]
fn pending_png_uses_new_fast_permission_without_a_repair_revision_change() {
    use super::super::{readback::fixture_pixels, still_png::{Worker, Priority, Outcome}};
    use crate::package::metadata::{AttemptLayout, PngCounters};
    for stop in [false, true] {
        let f = Fixture::with_start(false);
        f.handle.0.worker.fixture_boundary(f.receipt, false);
        f.handle.0.worker.fixture_repair_disk();
        fs::create_dir(f.root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(f.root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        worker.attach_live(f.policy.clone());
        let mut pixels = fixture_pixels(1);
        pixels.metadata.source_t_us = SessionTimeUs(150);
        pixels.metadata.recv_t_us = SessionTimeUs(151);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        f.read(0, 0, true); // one read cannot establish the settled tail
        let ticket = inbox.request(pixels, Priority::BeforeSeen, true, None).unwrap();
        let mut counters = PngCounters::default();
        worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
        assert!(ticket.poll().is_none(), "epoch has not yet been registered");
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        let revision = f.policy.repair_revision();
        f.read(1, 1, true);
        assert_eq!(f.policy.repair_revision(), revision, "stable reads do not invalidate old media");
        if stop { f.handle.0.worker.request_stop(); }
        worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
        let Some(Outcome::Saved { reference, reused: false }) = ticket.poll() else { panic!("the existing fast source proof must release the waiting PNG"); };
        assert!(layout.path(reference.kind).exists());
        assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), snapshots, "no new long proof");
        assert_eq!(counters.new_images, 1);
        assert!(!f.handle.0.worker.attempt_failed());
    }
}
