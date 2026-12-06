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
    fn with_start(started: bool) -> Self { Self::with_root(started, std::env::temp_dir()) }
    #[cfg(feature = "dev-log")]
    fn performance() -> Self {
        let parent = std::env::var_os("SCREEN_FIX_PERF_ROOT").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&parent).unwrap();
        Self::with_root(true, parent)
    }
    fn with_root(started: bool, parent: PathBuf) -> Self {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = parent.join(format!("screen-fix-live-{}-{nonce}", std::process::id()));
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
        if started { handle.epoch(receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}")); }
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
// Long metadata fixtures have no controller disk sampler. Supply healthy
// samples through the existing fixture path without weakening the real 3 s
// expiry or renewal checks. Drop joins the test-only sampler on success/unwind.
pub(in crate::platform::windows) struct HealthyDisk {
    stop: std::sync::mpsc::Sender<()>,
    join: Option<thread::JoinHandle<()>>,
}
impl HealthyDisk {
    fn start(fixture: &Fixture) -> Self { Self::for_worker(fixture.handle.0.worker.clone(), fixture.disk_gate.clone()) }
    pub(in crate::platform::windows) fn for_worker(worker: WorkerSession, disk_gate: Arc<Mutex<()>>) -> Self {
        {
            let _disk = disk_gate.lock().unwrap();
            worker.fixture_repair_disk();
        }
        let (stop, receiver) = std::sync::mpsc::channel();
        let join = thread::spawn(move || {
            while matches!(receiver.recv_timeout(Duration::from_millis(100)), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                let _disk = disk_gate.lock().unwrap();
                worker.fixture_repair_disk();
            }
        });
        Self { stop, join: Some(join) }
    }
}
impl Drop for HealthyDisk {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(join) = self.join.take() { let _ = join.join(); }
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
    let mut history = snapshot.history(&f.handle, AdmissionEpoch(1), SessionTimeUs(100), None).unwrap().ready().unwrap();
    assert!(!history.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds::new(SessionTimeUs(35), SessionTimeUs(35)).unwrap(), &|| Ok(())).unwrap());
}
#[test]
fn stop_transfers_png_work_without_marking_an_unexamined_source() {
    let f = Fixture::new(); f.read(0, 0, true);
    let mut snapshot = f.handle.snapshot(true).unwrap();
    // Exercise the existing transfer of actual sort work, not an unused path.
    snapshot.prepare_directory().unwrap();
    let directory = snapshot.directory.clone();
    let stop = Receipt { qpc: QpcTick(1000), boundary: AdmissionBoundary { time: SessionTimeUs(1000), qpc: QpcTick(1000), ..f.receipt.boundary }, ..f.receipt };
    // The boundary fixture does not latch the request observed by live PNG work.
    f.handle.0.worker.request_stop();
    assert!(f.handle.0.worker.stop_requested());
    f.handle.0.worker.fixture_stop(stop);
    assert_eq!(snapshot.history(&f.handle, AdmissionEpoch(1), SessionTimeUs(100), None).err().unwrap().kind(), io::ErrorKind::Interrupted);
    assert_eq!(f.handle.correct_images(&mut Vec::new(), &mut ImageProgress::default(), 0).unwrap(), ImageCorrection::Stopped);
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
    let f = Fixture::new();
    let mut bundle_progress = bundles::Progress::default(); f.read(0, 0, true); f.read(1, 1, true);
    let _heartbeat = HealthyDisk::start(&f);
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
    f.handle.register_video(&summary, &index, 0).unwrap_or_else(|error| panic!("{error}"));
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
        assert!(!bundles::process(&f.handle, &snapshot, generation, &mut bundle_progress).unwrap().pending());
        bundles::finish_pass(&f.handle,true).unwrap();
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
        assert!(!bundles::process(&f.handle, &snapshot, generation, &mut bundle_progress).unwrap().pending());
        bundles::finish_pass(&f.handle,true).unwrap();
        let unchanged: serde_json::Value = read_json(&bundle.join("CURRENT.json")).unwrap();
        assert_eq!(unchanged["version"], current["version"]);
        // Force a new exact artifact for a retained same-grant read, then
        // prove equivalent full decisions do not reopen old MP4/provenance.
        let identity_before=f.handle.0.history.proof_identity(1,None).unwrap().unwrap().0;
        f.read(reopen+2,reopen+2,true);
        let same=f.handle.snapshot(false).unwrap();
        drop(same.history(&f.handle,AdmissionEpoch(1),same.fence,None).unwrap().ready().unwrap());
        assert_eq!(f.handle.0.history.proof_identity(1,None).unwrap().unwrap().0,identity_before);
        let provenance=current_root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
        let hidden=provenance.with_extension("fixture-hidden"); fs::rename(&provenance,&hidden).unwrap();
        let mut hidden_media=Vec::new();
        for segment in &current_video.segments {
            let path=current_root.join(ArtifactKind::VideoSegment { monitor:current_video.monitor,segment:segment.segment }.relative_uri());
            let hidden=path.with_extension("fixture-hidden");fs::rename(&path,&hidden).unwrap();hidden_media.push((path,hidden));
        }
        bundles::dirty(&f.handle,"1-1",false).unwrap();
        assert!(!bundles::process(&f.handle,&same,generation, &mut bundle_progress).unwrap().pending());
        bundles::finish_pass(&f.handle,true).unwrap();
        fs::rename(hidden,provenance).unwrap();for (path,hidden) in hidden_media { fs::rename(hidden,path).unwrap(); }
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
    let mut history = snapshot.history(&f.handle, AdmissionEpoch(1), SessionTimeUs(200), None).unwrap().ready().unwrap();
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
    let mut progress = ImageProgress::default();
    assert_eq!(f.handle.correct_images(&mut images, &mut progress, 3).unwrap(), ImageCorrection::Complete);
    assert!(f.root.join(&shared).is_file()); assert!(!f.root.join(&revoked).exists());
    assert_eq!(images.len(),1); assert_eq!(images[0].file,shared);
    assert!(!f.handle.image_withdrawn(frame(1,100).id).unwrap());
    assert!(f.handle.image_withdrawn(frame(2,150).id).unwrap());
    assert!(f.handle.image_withdrawn(frame(3,150).id).unwrap());
    f.read(400,400,true);
    assert_eq!(f.handle.correct_images(&mut images, &mut progress, 3).unwrap(), ImageCorrection::Complete);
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
    handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}"));
    Writer::create(&root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap().finish(&|| Ok(())).unwrap();
    f.handle.0.worker.fixture_repair_ready(); f.handle.0.worker.begin_repair().unwrap();
    let mut streams = std::collections::BTreeMap::new(); streams.insert(StreamId::Frames, StreamSummary::default());
    owner.finish(&mut [], &mut streams).unwrap();
    assert!(owner.join.is_none());
    assert!(handle.0.registration.lock().unwrap().closed);
    assert!(!root.join("live_repair/bundles").exists());
    assert!(!f.handle.0.worker.attempt_failed(), "successful finish precedes the deliberately invalid transfer");
    assert!(handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(1))).is_err());
    assert!(f.handle.0.worker.attempt_failed(), "a rejected post-close transfer reports its existing fault");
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
        worker.fixture_provenance_sequence(1);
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
                f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}"));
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
            f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap_or_else(|error| panic!("{error}"));
            let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100), ..f.receipt.boundary };
            f.handle.epoch(opening, SelectedSourceKind::Ordinary, Some(SessionTimeUs(140))).unwrap_or_else(|error| panic!("{error}"));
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
    worker.fixture_provenance_sequence(1);
    thread::scope(|scope| {
        let (png, lanes, resume, iterations) = (png, lanes, resume, iterations);
        let session = &f.handle.0.worker;
        let task = scope.spawn(move || worker.run(&layout, journal, session));
        iterations.recv_timeout(Duration::from_secs(8)).unwrap();
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        assert_eq!(snapshots, 1);
        assert!(f.root.join(&file).exists());
        // Initial shared-history adoption publishes a new authority revision.
        // Let that real notification settle before measuring unrelated wakes.
        resume.send(()).unwrap();
        iterations.recv_timeout(Duration::from_secs(8)).unwrap();
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        assert_eq!(snapshots, 2);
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
        f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap_or_else(|error| panic!("{error}"));
        f.handle.epoch(AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100), ..f.receipt.boundary },
            SelectedSourceKind::Ordinary, Some(SessionTimeUs(140))).unwrap_or_else(|error| panic!("{error}"));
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

// Stop after the pending descriptor has been flushed but before its atomic
// publication. Channels make the race reproducible without timing sleeps.
fn hold_registration(handle: &Handle) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::SyncSender<()>) {
    let (arrived, waiting) = std::sync::mpsc::sync_channel(0);
    let (release, resume) = std::sync::mpsc::sync_channel(0);
    *handle.0.registration_publish.lock().unwrap() = Some(Box::new(move || {
        arrived.send(()).unwrap();
        resume.recv().unwrap();
    }));
    (waiting, release)
}

#[test]
fn delayed_epoch_publication_keeps_png_observation_responsive_and_atomic() {
    let f = Fixture::new();
    let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
    let before = f.handle.revisions(&f.policy);
    let (waiting, release) = hold_registration(&f.handle);
    let writer = f.handle.clone();
    let write = thread::spawn(move || writer.epoch(opening, SelectedSourceKind::Ordinary, None));
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(f.handle.0.root.join("epochs/2.pending").is_file());
    assert_eq!(f.handle.read_epoch(opening.epoch).err().unwrap().kind(), io::ErrorKind::NotFound);
    let reader = f.handle.clone();
    let policy = f.policy.clone();
    let (observed, observation) = std::sync::mpsc::sync_channel(1);
    let read = thread::spawn(move || observed.send(reader.observe(&policy).map(|o| o.revisions)).unwrap());
    let result = observation.recv_timeout(Duration::from_secs(2));
    // Always release the writer before asserting the responsiveness result.
    release.send(()).unwrap();
    write.join().unwrap().unwrap_or_else(|error| panic!("{error}")); read.join().unwrap();
    assert_eq!(result.unwrap().unwrap(), before);
    assert_eq!(f.handle.read_epoch(opening.epoch).unwrap().epoch, opening.epoch);
    assert_eq!(f.handle.registration_revision(), before.registration + 1);
    assert_eq!(f.handle.registration_state().unwrap(), (2, false));
}

#[test]
fn closure_accounts_for_reserved_generation_and_rejects_later_transfers() {
    let f = Fixture::new();
    for generation in [0, 7] {
        { let mut state = f.handle.0.registration.lock().unwrap(); state.generation = generation; state.closed = false; }
        let transfer = f.handle.reserve(false).unwrap();
        { f.handle.0.registration.lock().unwrap().closed = true; }
        assert_eq!(f.handle.registration_state().unwrap(), (generation, false));
        transfer.commit();
        assert_eq!(f.handle.registration_state().unwrap(), (generation + 1, true));
        assert!(f.handle.reserve(false).is_err());
    }
}

#[test]
fn failed_preparation_and_unwind_release_reservation_without_generation_reuse() {
    for unwind in [false, true] {
        let f = Fixture::new();
        let before = f.handle.registration_state().unwrap().0;
        if unwind {
            let handle = f.handle.clone();
            assert!(thread::spawn(move || {
                let _transfer = handle.reserve(false).unwrap();
                panic!("Simulated registration owner unwind");
            }).join().is_err());
        } else {
            // Fail actual durable preparation before an epoch can become visible.
            fs::create_dir(f.handle.0.root.join("epochs/2.pending")).unwrap();
            let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
            assert!(f.handle.epoch(opening, SelectedSourceKind::Ordinary, None).is_err());
            assert!(!f.handle.0.root.join("epochs/2.json").exists());
        }
        let state = f.handle.0.registration.lock().unwrap();
        assert_eq!(state.generation, before); assert!(!state.in_flight); assert!(state.failed);
        drop(state);
        assert!(f.handle.registration_state().is_err());
        assert!(f.handle.reserve(false).is_err());
    }
}

#[test]
fn epoch_no_change_completes_transfer_and_competing_close_cannot_reopen() {
    let f = Fixture::new();
    let before = f.handle.registration_state().unwrap().0;
    f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(f.handle.registration_state().unwrap().0, before);
    assert!(!f.handle.0.registration.lock().unwrap().in_flight);
    let (waiting, release) = hold_registration(&f.handle);
    let close = f.handle.clone(); let opening = f.receipt.boundary;
    let closing = thread::spawn(move || close.epoch(opening, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))));
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    let open = f.handle.clone();
    let reopening = thread::spawn(move || open.epoch(opening, SelectedSourceKind::Ordinary, None));
    release.send(()).unwrap();
    closing.join().unwrap().unwrap_or_else(|error| panic!("{error}")); reopening.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(f.handle.read_epoch(opening.epoch).unwrap().end, Some(SessionTimeUs(100)));
    assert_eq!(f.handle.registration_state().unwrap().0, before + 1);
    assert!(!f.handle.0.registration.lock().unwrap().failed);
}

#[test]
fn counter_exhaustion_and_closed_registration_precede_durable_preparation() {
    for epoch_counter in [false, true] {
        let f = Fixture::new();
        {
            let mut state = f.handle.0.registration.lock().unwrap();
            if epoch_counter { state.epoch_revision = u64::MAX; } else { state.generation = u64::MAX; }
        }
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
        assert!(f.handle.epoch(opening, SelectedSourceKind::Ordinary, None).is_err());
        assert!(!f.handle.0.root.join("epochs/2.pending").exists());
        assert!(!f.handle.0.registration.lock().unwrap().in_flight);
    }
    let f = Fixture::new();
    f.handle.0.registration.lock().unwrap().closed = true;
    assert!(f.handle.epoch(AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary },
        SelectedSourceKind::Ordinary, None).is_err());
    assert_eq!(f.handle.registration_state().unwrap(), (1, true));
    assert!(!f.handle.0.root.join("epochs/2.pending").exists());
}

#[test]
fn cancellation_during_preparation_aborts_without_publishing_epoch() {
    let f = Fixture::new();
    let (waiting, release) = hold_registration(&f.handle);
    let handle = f.handle.clone();
    let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
    let write = thread::spawn(move || handle.epoch(opening, SelectedSourceKind::Ordinary, None));
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    f.handle.0.cancel.store(true, Ordering::Release);
    release.send(()).unwrap();
    assert!(write.join().unwrap().is_err());
    assert!(!f.handle.0.root.join("epochs/2.json").exists());
    let state = f.handle.0.registration.lock().unwrap();
    assert!(!state.in_flight); assert!(state.failed); assert_eq!(state.generation, 1);
}

fn handoff_fixture(f: &Fixture, monitor: MonitorId) -> (crate::package::metadata::SegmentSummary, super::super::slots::Row, PathBuf) {
    use crate::{package::{ArtifactKind, metadata::{SegmentSummary, SegmentEncoding, VideoCapacity, Geometry}},
        protocol::SegmentId};
    use super::super::slots::{Source as FrameSource, Row, Slot};
    let mut metadata = frame(1, 100);
    metadata.id.monitor = monitor; metadata.geometry.id.monitor = monitor;
    let slot = Slot { index: 0, start: SessionTimeUs(100), end: SessionTimeUs(200) };
    let mut row = Row::pending(monitor, AdmissionEpoch(1), slot, slot.end, slot.end,
        Some(FrameSource { metadata: &metadata, change: Some(1.0), repeated: false }), Some(false));
    row.verified(SegmentId(1), 0, 0, 1_000);
    let summary = SegmentSummary { monitor: monitor, segment: SegmentId(1), frame_count: 1,
        common_start_us: SessionTimeUs(100), local_end_100ns: 1_000, published_bytes: Some(8),
        encoding: Some(SegmentEncoding { admission_epoch: AdmissionEpoch(1), first_frame: metadata.id,
            first_geometry: GeometryEpoch(1), fps: 10, software: true, configured_peak_bitrate: 1_000_000,
            configured_mean_bitrate: 1_000_000, capacity: VideoCapacity { segment_pictures: 1, staged_slots: 2 },
            slot_decision_grace_us: 0, rejected_encoders: Vec::new() }),
        geometry: Geometry { display_id: "handoff-fixture".into(), desktop_rect: [0,0,320,240], source_size: [320,240],
            video_size: [320,240], content_rect: None, video_scale: None } };
    // This fixture tests the verifier-to-registration boundary, not the codec;
    // existing real-codec fixtures establish the verifier's released-file input.
    let media = f.root.join(ArtifactKind::VideoSegment { monitor: monitor, segment: SegmentId(1) }.relative_uri());
    fs::create_dir_all(media.parent().unwrap()).unwrap(); fs::write(&media, b"released").unwrap();
    (summary, row, media)
}

#[test]
fn zero_based_monitor_bundle_registration_and_dirty_routes_preserve_identity() {
    use crate::{package::ArtifactKind, protocol::SegmentId};
    let f = Fixture::new();
    for monitor in [MonitorId(0), MonitorId(1)] {
        let (summary, row, media) = handoff_fixture(&f, monitor);
        let id = row.frame_id.unwrap();
        let before = f.handle.0.registration.lock().unwrap().generation;
        f.handle.register_video(&summary, &[row], 0).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(f.handle.0.registration.lock().unwrap().generation, before + 1);
        let name = format!("{}-1", monitor.0);
        let root = f.handle.0.root.join("bundles").join(&name);
        assert!(root.join("READY.json").is_file());
        assert!(!media.exists());
        assert!(root.join("0").join(ArtifactKind::VideoSegment { monitor, segment: SegmentId(1) }.relative_uri()).is_file());
        let dirty = f.handle.0.root.join("dirty-video").join(format!("{name}-h"));
        assert!(dirty.is_file());
        let claim = f.handle.0.root.join("work-video").join(format!("{name}-h"));
        fs::rename(&dirty, &claim).unwrap();
        bundles::finish_pass(&f.handle, false).unwrap();
        assert!(!claim.exists());
        assert!(dirty.is_file());
        fs::remove_file(&dirty).unwrap();
        bundles::dirty_epoch(&f.handle.0.root, 1, None).unwrap();
        assert!(dirty.is_file());
        f.handle.withdraw_capture(id).unwrap();
        assert!(f.handle.0.root.join("dirty-video").join(format!("{name}-w")).is_file());
    }
    for malformed in ["0-0", "00-1", "0-01", "-1", "0-1-extra", "4294967296-1"] {
        assert!(bundles::dirty(&f.handle, malformed, false).is_err());
    }
    assert!(!f.handle.0.worker.attempt_failed());
}

#[test]
fn durable_bundle_stays_future_until_commit_even_when_closure_and_cancel_arrive() {
    use crate::{package::ArtifactKind, protocol::SegmentId};
    let f = Fixture::new();
    let mut bundle_progress = bundles::Progress::default();
    let (summary, row, media) = handoff_fixture(&f, MonitorId(1));
    let frame_id=row.frame_id.unwrap();
    let before = f.handle.revisions(&f.policy);
    let (publishing, publish) = hold_registration(&f.handle);
    let (arrived, waiting) = std::sync::mpsc::sync_channel(0);
    let (release, resume) = std::sync::mpsc::sync_channel(0);
    *f.handle.0.registration_commit.lock().unwrap() = Some(Box::new(move || {
        arrived.send(()).unwrap(); resume.recv().unwrap();
    }));
    let handle = f.handle.clone();
    let handoff = thread::spawn(move || handle.register_video(&summary, &[row], 0));
    publishing.recv_timeout(Duration::from_secs(2)).unwrap();
    let root = f.handle.0.root.join("bundles/1-1");
    assert!(root.join("READY.pending").is_file());
    assert!(!root.join("READY.json").exists());
    f.handle.withdraw_capture(frame_id).unwrap();
    assert!(f.handle.0.root.join("dirty-video/1-1-w").is_file(),"withdrawal follows the prepared reverse link without taking the transfer gate");
    let observer = f.handle.clone(); let policy = f.policy.clone();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let observing = thread::spawn(move || send.send(observer.observe(&policy).map(|o| o.revisions)).unwrap());
    let observed = receive.recv_timeout(Duration::from_secs(2));
    publish.send(()).unwrap();
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    observing.join().unwrap();
    let observed=observed.unwrap().unwrap();
    assert_eq!(observed.registration,before.registration);
    assert!(observed.capture>before.capture);
    let ready: serde_json::Value = read_json(&root.join("READY.json")).unwrap();
    let current: serde_json::Value = read_json(&root.join("CURRENT.json")).unwrap();
    assert_eq!(ready["generation"], 2); assert_eq!(current["version"], 0);
    assert!(!media.exists()); assert!(root.join("0").join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(1) }.relative_uri()).is_file());
    assert_eq!(f.handle.registration_state().unwrap(), (1, false));
    let snapshot = f.handle.snapshot(false).unwrap();
    assert!(bundles::process(&f.handle, &snapshot, 1, &mut bundle_progress).unwrap().epoch_registration);
    assert!(!root.join("1").exists(), "future READY must not start repair");
    f.handle.0.registration.lock().unwrap().closed = true;
    f.handle.0.cancel.store(true, Ordering::Release);
    release.send(()).unwrap(); handoff.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(f.handle.registration_state().unwrap(), (2, true));
    assert_eq!(f.handle.registration_revision(), 1, "bundle commit does not dirty PNG epoch history");
    assert!(!f.handle.0.registration.lock().unwrap().failed);
}

#[test]
fn transfer_failure_reports_original_nested_io_cause_before_abort_wakes_owner() {
    struct Denied;
    impl std::io::Read for Denied {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Err(io::Error::from_raw_os_error(5)) }
    }
    let f = Fixture::new();
    let transfer = f.handle.reserve(false).unwrap();
    let json = serde_json::from_reader::<_, serde_json::Value>(Denied).unwrap_err();
    let error = transfer.finish(Err(io::Error::other(json))).unwrap_err();
    let detail = serde_json::to_value(error.io.as_ref().unwrap()).unwrap();
    assert_eq!(detail["cause"]["type"], "json");
    assert_eq!(detail["cause"]["native_code"], 5);
    let returned = error.to_error(crate::package::diagnostics::FailureComponent::Video);
    let original = f.handle.0.worker.fault_outcome().error.unwrap();
    assert_eq!(serde_json::to_value(original.cause().failure).unwrap(),
        serde_json::to_value(returned.cause().failure).unwrap());
    assert!(f.handle.registration_state().is_err());
    // A subsequent owner failure cannot displace the already reported cause.
    let generic = f.handle.failure(invalid());
    assert_ne!(serde_json::to_value(generic.to_error(crate::package::diagnostics::FailureComponent::Video).cause().failure).unwrap(),
        serde_json::to_value(original.cause().failure).unwrap());
    assert_eq!(serde_json::to_value(f.handle.0.worker.fault_outcome().error.unwrap().cause().failure).unwrap(),
        serde_json::to_value(original.cause().failure).unwrap());
}

#[test]
fn actual_finish_waits_for_reserved_zero_and_nonzero_generations_and_abort_wakes_run() {
    use crate::package::{ArtifactKind, revocation::rows::Writer};
    for (generation, fail) in [(0, false), (1, false), (0, true), (1, true)] {
        let f = Fixture::new();
        let root = f.root.join("reserved-owner");
        fs::create_dir(&root).unwrap(); fs::create_dir(root.join("raw")).unwrap();
        Writer::create(&root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri()))
            .unwrap().finish(&|| Ok(())).unwrap();
        let policy = FramePolicy::default();
        let mut owner = Owner::start(&root, &f.handle.0.worker, f.journal.as_ref().unwrap().recorder(), policy).unwrap();
        let handle = owner.handle();
        if generation != 0 {
            handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
        }
        let transfer = handle.reserve(true).unwrap();
        let (observe, observed) = std::sync::mpsc::sync_channel(4);
        *handle.0.registration_observe.lock().unwrap() = Some(observe);
        f.handle.0.worker.fixture_repair_ready(); f.handle.0.worker.begin_repair().unwrap();
        let finish = thread::spawn(move || {
            let mut streams = std::collections::BTreeMap::new();
            streams.insert(StreamId::Frames, StreamSummary::default());
            owner.finish(&mut [], &mut streams)
        });
        loop {
            let (seen_generation, closed, in_flight, failed) = observed.recv_timeout(Duration::from_secs(8)).unwrap();
            if closed {
                assert_eq!(seen_generation, generation); assert!(in_flight); assert!(!failed);
                break;
            }
        }
        assert!(!finish.is_finished(), "closure must account for the reserved owner");
        if fail { drop(transfer); } else {
            // Commit a real complete registration, not a counter with a
            // missing ledger entry that incremental adoption must reject.
            let domain = Epoch { epoch: f.receipt.boundary.epoch, start: f.receipt.boundary.time,
                source: SelectedSourceKind::Ordinary, end: (generation != 0).then_some(SessionTimeUs(100)) };
            handle.publish_registration(&handle.0.root.join("epochs/1.json"), &domain).unwrap();
            write_json(&handle.0.root.join("registrations").join(format!("{}.json", transfer.generation)),
                &Registered::Epoch { domain }).unwrap();
            transfer.commit();
        }
        let result = finish.join().unwrap();
        if fail {
            assert!(result.is_err());
            assert!(root.join("live_repair/bundles").is_dir(), "failed ownership cannot install");
        } else {
            result.unwrap();
            assert_eq!(handle.registration_state().unwrap(), (generation + 1, true));
            assert!(!root.join("live_repair/bundles").exists());
        }
    }
}

#[test]
fn competing_monitor_handoffs_keep_one_preparation_and_distinct_committed_generations() {
    let f = Fixture::new();
    let (first, first_row, _) = handoff_fixture(&f, MonitorId(1));
    let (second, second_row, _) = handoff_fixture(&f, MonitorId(2));
    let (publishing, publish) = hold_registration(&f.handle);
    let handle = f.handle.clone();
    let first = thread::spawn(move || handle.register_video(&first, &[first_row], 0));
    publishing.recv_timeout(Duration::from_secs(2)).unwrap();
    let (started, starting) = std::sync::mpsc::sync_channel(0);
    let handle = f.handle.clone();
    let second = thread::spawn(move || {
        started.send(()).unwrap();
        handle.register_video(&second, &[second_row], 0)
    });
    starting.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(f.handle.0.registration.lock().unwrap().in_flight);
    assert!(!f.handle.0.root.join("bundles/2-1").exists());
    publish.send(()).unwrap();
    first.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
    second.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(f.handle.registration_state().unwrap(), (3, false));
    for (monitor, generation) in [(1, 2), (2, 3)] {
        let ready: serde_json::Value = read_json(&f.handle.0.root.join(format!("bundles/{monitor}-1/READY.json"))).unwrap();
        assert_eq!(ready["generation"], generation);
    }
    let state = f.handle.0.registration.lock().unwrap();
    assert!(!state.in_flight); assert!(!state.failed);
}

#[test]
fn actual_shared_permission_queries_reuse_one_index_and_retained_stable_reads() {
    let f = Fixture::new(); f.read(0, 0, true);
    assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
    let initial = f.handle.0.history.metrics();
    assert_eq!(initial.indexes, 1); assert_eq!(initial.normalized, 1);
    for sequence in 2..12 {
        assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true));
    }
    let shared = f.handle.0.history.metrics();
    assert_eq!(shared.indexes, initial.indexes); assert_eq!(shared.normalized, initial.normalized);
    // Raw progress advances, but this existing positive historical interval
    // must not require another admission reduction for same-grant reads.
    f.read(20, 20, true); f.read(30, 30, true);
    assert_eq!(f.handle.image_permission(&frame(20, 10)).unwrap(), Permission::Decided(true));
    let stable = f.handle.0.history.metrics();
    assert_eq!(stable.normalized, 3); assert_eq!(stable.indexes, initial.indexes);
    assert!(stable.resident <= 32 && stable.leases <= 66);
}

#[test]
fn old_snapshot_refreshes_after_another_owner_advanced_without_a_future_event() {
    let f = Fixture::new(); f.read(0, 0, true);
    let old = f.handle.snapshot(false).unwrap();
    let observed = f.handle.observe(&f.policy).unwrap();
    f.event(20, 50); f.read(60, 60, false);
    assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
    let adopted = f.handle.observe(&f.policy).unwrap();
    assert!(PendingProof { observed: observed.revisions, wait: WaitFor::history() }.ready(adopted));
    let before = f.handle.0.history.metrics();
    // The publication has ALREADY happened. This old snapshot must explicitly
    // refresh now; waiting for a later producer would never release this call.
    let mut history = old.history(&f.handle, AdmissionEpoch(1), old.fence, None).unwrap().ready().unwrap();
    assert!(!history.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds::new(SessionTimeUs(25), SessionTimeUs(25)).unwrap(), &|| Ok(())).unwrap());
    let after = f.handle.0.history.metrics();
    assert_eq!(after.normalized, before.normalized); assert_eq!(after.indexes, before.indexes);
    assert_eq!(f.handle.observe(&f.policy).unwrap().revisions, adopted.revisions);
}

#[test]
fn busy_history_builder_keeps_real_observers_responsive_and_publishes_pending_readiness() {
    let f = Fixture::new(); f.read(0, 0, true);
    let (entered, waiting) = std::sync::mpsc::sync_channel(0);
    let (resume, next) = std::sync::mpsc::sync_channel(0);
    f.handle.0.history.fixture_gate(entered, next);
    thread::scope(|scope| {
        let (resume, waiting) = (resume, waiting);
        let first = scope.spawn(|| f.handle.image_permission(&frame(1, 10)));
        waiting.recv_timeout(Duration::from_secs(8)).expect("real history builder entered its owned work");
        let before = f.handle.observe(&f.policy).unwrap();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let handle = &f.handle;
        scope.spawn(move || { send.send(handle.image_permission(&frame(2, 20))).unwrap(); });
        let pending = receive.recv_timeout(Duration::from_secs(8)).expect("another permission query cannot wait on foreign history IO").unwrap();
        let Permission::Pending(wait) = pending else { panic!("a busy build is not permission"); };
        assert!(wait.history && wait.fence.is_none());
        resume.send(()).unwrap();
        assert_eq!(first.join().unwrap().unwrap(), Permission::Decided(true));
        let published = f.handle.observe(&f.policy).unwrap();
        assert!(PendingProof { observed: before.revisions, wait }.ready(published));
        assert_eq!(f.handle.image_permission(&frame(2, 20)).unwrap(), Permission::Decided(true));
    });
    let metrics = f.handle.0.history.metrics();
    assert_eq!(metrics.indexes, 1); assert_eq!(metrics.normalized, 1);
}

#[test]
fn evicted_disk_head_reopens_without_reducing_history_and_pinned_old_index_survives_replace() {
    let f = Fixture::new(); f.read(0, 0, true);
    let old = f.handle.snapshot(false).unwrap();
    let mut pinned = old.history(&f.handle, AdmissionEpoch(1), old.fence, None).unwrap().ready().unwrap();
    let old_directory = f.root.join("live_repair/history-cache/indices").join(format!("{}-1", old.number));
    assert!(old_directory.is_dir());
    let before = f.handle.0.history.metrics();
    f.handle.0.history.fixture_evict();
    assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
    assert_eq!(f.handle.0.history.metrics().indexes, before.indexes);
    f.event(20, 50); f.read(60, 60, false);
    assert_eq!(f.handle.image_permission(&frame(2, 25)).unwrap(), Permission::Decided(false));
    assert!(old_directory.is_dir(), "a selected reader pins its retired immutable directory");
    assert!(pinned.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds::new(SessionTimeUs(25), SessionTimeUs(25)).unwrap(), &|| Ok(())).unwrap(), "old view retains its observed prefix");
    drop(pinned);
    assert!(!old_directory.exists(), "head replacement and final view release reclaim the old metadata");
}

#[test]
fn future_private_head_preparation_does_not_poison_a_real_resident_lookup() {
    let f = Fixture::new(); f.read(0, 0, true);
    let old = f.handle.snapshot(false).unwrap();
    drop(old.history(&f.handle, AdmissionEpoch(1), old.fence, None).unwrap().ready().unwrap());
    f.event(20, 50); f.read(60, 60, false);
    let (entered, waiting) = std::sync::mpsc::sync_channel(0);
    let (resume, next) = std::sync::mpsc::sync_channel(0);
    thread::scope(|scope| {
        let handle = &f.handle;
        let build = scope.spawn(move || {
            crate::package::revocation::journal::incremental::fixture_head_prepare_pause(move || {
                entered.send(()).unwrap(); next.recv().unwrap();
            });
            handle.image_permission(&frame(2, 25))
        });
        waiting.recv_timeout(Duration::from_secs(8)).expect("paused before the unpublished head leaf is complete");
        let mut history = old.history(&f.handle, AdmissionEpoch(1), old.fence, None).unwrap().ready().unwrap();
        assert!(history.permits_capture(1, SelectedSourceKind::Ordinary,
            Bounds::new(SessionTimeUs(10), SessionTimeUs(10)).unwrap(), &|| Ok(())).unwrap());
        resume.send(()).unwrap();
        assert_eq!(build.join().unwrap().unwrap(), Permission::Decided(false));
    });
}

#[test]
fn more_than_resident_capacity_reopens_without_dirtying_a_closing_observation() {
    let f = Fixture::new();
    let _disk = HealthyDisk::start(&f);
    let mut previous = f.receipt.boundary;
    for epoch in 2..=34 {
        let at = SessionTimeUs((epoch as i64 - 1) * 100);
        f.handle.epoch(previous, SelectedSourceKind::Ordinary, Some(at)).unwrap_or_else(|e| panic!("{e}"));
        previous = AdmissionBoundary { epoch: AdmissionEpoch(epoch), time: at, qpc: QpcTick(at.0) };
        f.handle.epoch(previous, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
    }
    let snapshot = f.handle.snapshot(false).unwrap();
    for epoch in 1..=34 {
        drop(snapshot.history(&f.handle, AdmissionEpoch(epoch), snapshot.fence, None).unwrap().ready().unwrap());
    }
    let before = f.handle.observe(&f.policy).unwrap();
    assert_eq!(f.handle.0.history.metrics().resident, 32);
    for _ in 0..2 {
        for epoch in 1..=34 {
            drop(snapshot.history(&f.handle, AdmissionEpoch(epoch), snapshot.fence, None).unwrap().ready().unwrap());
        }
        assert_eq!(f.handle.observe(&f.policy).unwrap().revisions, before.revisions,
            "pure disk-head reopen/LRU eviction cannot invalidate a checked closing pass");
    }
}

#[test]
fn original_history_failure_is_reported_before_a_concurrent_abort_observer() {
    struct Denied;
    impl std::io::Read for Denied {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Err(io::Error::from_raw_os_error(5)) }
    }
    let f = Fixture::new(); f.read(0, 0, true);
    let (entered, waiting) = std::sync::mpsc::sync_channel(0);
    let (resume, next) = std::sync::mpsc::sync_channel(0);
    thread::scope(|scope| {
        let handle = &f.handle;
        let build = scope.spawn(move || {
            let json = serde_json::from_reader::<_, serde_json::Value>(Denied).unwrap_err();
            cache::fixture_failure(io::Error::other(json), move || { entered.send(()).unwrap(); next.recv().unwrap(); });
            handle.image_permission(&frame(1, 10))
        });
        waiting.recv_timeout(Duration::from_secs(8)).expect("original cause reported before reservation abort");
        let original = f.handle.0.worker.fault_outcome().error.unwrap();
        let _ = f.handle.failure(invalid());
        assert_eq!(serde_json::to_value(f.handle.0.worker.fault_outcome().error.unwrap().cause().failure).unwrap(),
            serde_json::to_value(original.cause().failure).unwrap());
        resume.send(()).unwrap();
        let returned = super::super::io_error("History fixture outer I/O bridge", build.join().unwrap().unwrap_err())
            .to_error(crate::package::diagnostics::FailureComponent::Video);
        assert_eq!(serde_json::to_value(returned.cause().failure).unwrap(), serde_json::to_value(original.cause().failure).unwrap());
    });
}

#[test]
fn resident_history_uses_owned_metadata_without_rereading_catalog_or_head() {
    let f = Fixture::new(); f.read(0, 0, true);
    let snapshot = f.handle.snapshot(false).unwrap();
    drop(snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, None).unwrap().ready().unwrap());
    let root = f.handle.0.root.join("history-cache");
    let authority: serde_json::Value = read_json(&root.join("ROOT.json")).unwrap();
    let catalog = root.join(authority["authority"]["heads"][0].as_str().unwrap());
    let original = fs::read(&catalog).unwrap();
    let transaction = u64::from_le_bytes(original[24..32].try_into().unwrap());
    let leaf = root.join("transactions").join(transaction.to_string()).join("head-1.json");
    let before = f.handle.0.history.metadata_counts();
    // These are already validated, immutable descriptors, not live files read
    // on every query. A disk loss is checked when that metadata is needed again.
    fs::write(&catalog, &original[..original.len()-16]).unwrap();
    fs::remove_file(&leaf).unwrap();
    let mut history = snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, None).unwrap().ready().unwrap();
    assert!(history.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap(), &|| snapshot.check()).unwrap());
    let after = f.handle.0.history.metadata_counts();
    assert_eq!(after.0, before.0, "matching resident metadata requires no Head/catalog read");
    assert!(after.1 > before.1, "the real resident lookup must serve the query");
}

#[test]
fn committed_catalog_record_and_selected_head_loss_fail_closed_after_eviction() {
    // Each fault has a fresh owner so one failure cannot make later cases pass
    // merely because an earlier request already failed the session.
    for lost in [8, 16, 0] {
        let f = Fixture::new(); f.read(0, 0, true);
        let snapshot = f.handle.snapshot(false).unwrap();
        drop(snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, None).unwrap().ready().unwrap());
        let indexes = f.handle.0.history.metrics().indexes;
        f.handle.0.history.fixture_evict();
        let before = f.handle.0.history.metadata_counts().0;
        drop(snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, None).unwrap().ready().unwrap());
        assert!(f.handle.0.history.metadata_counts().0 > before, "healthy cold lookup reads committed metadata");
        assert_eq!(f.handle.0.history.metrics().indexes, indexes, "eviction reopens, not reconstructs, a valid index");

        let root = f.handle.0.root.join("history-cache");
        let authority: serde_json::Value = read_json(&root.join("ROOT.json")).unwrap();
        let catalog = root.join(authority["authority"]["heads"][0].as_str().unwrap());
        let original = fs::read(&catalog).unwrap();
        if lost == 0 {
            let transaction = u64::from_le_bytes(original[24..32].try_into().unwrap());
            fs::remove_file(root.join("transactions").join(transaction.to_string()).join("head-1.json")).unwrap();
        } else {
            fs::write(&catalog, &original[..original.len()-lost]).unwrap();
        }
        f.handle.0.history.fixture_evict();
        let before = f.handle.0.history.metadata_counts().0;
        let candidate = frame(1, 0);
        assert!(f.handle.image_permission(&candidate).is_err(),
            "required disk metadata must fail closed: lost catalog bytes={lost} (0 means missing Head)");
        assert!(!f.handle.image_withdrawn(candidate.id).unwrap(), "an I/O failure is not a proven temporal withdrawal");
        assert!(f.handle.0.history.metadata_counts().0 > before, "the fault must reach the disk lookup");
        assert_eq!(f.handle.0.history.metrics().indexes, indexes, "corruption must not be hidden by rebuilding");
    }
}

#[test]
fn one_reservation_reclaims_intermediate_catalogs_and_keeps_pinned_previous_and_final() {
    let f = Fixture::new(); f.read(0, 0, true);
    assert_eq!(f.handle.image_permission(&frame(1,10)).unwrap(), Permission::Decided(true));
    let cache = f.handle.0.root.join("history-cache");
    let catalog = || -> PathBuf {
        let root: serde_json::Value = read_json(&cache.join("ROOT.json")).unwrap();
        cache.join(root["authority"]["heads"][0].as_str().unwrap())
    };
    let previous = catalog();
    let release = f.handle.0.history.fixture_pin_root();
    // One actual permission reservation performs synchronize, ingest, prove.
    f.handle.epoch(f.receipt.boundary,SelectedSourceKind::Ordinary,Some(SessionTimeUs(100))).unwrap_or_else(|e| panic!("{e}"));
    f.event(20,50); f.read(60,60,false);
    assert_eq!(f.handle.image_permission(&frame(2,25)).unwrap(), Permission::Decided(false));
    let current = catalog(); assert_ne!(previous,current);
    assert!(previous.is_file() && current.is_file());
    let catalogs = || -> Vec<PathBuf> {
        fs::read_dir(cache.join("transactions")).unwrap().map(|e| e.unwrap().path().join("head-catalog"))
            .filter(|p| p.is_file()).collect()
    };
    let found = catalogs();
    assert_eq!(found.len(),2,"never-public synchronize/ingest catalogs are retired by the same reservation");
    assert!(found.contains(&previous) && found.contains(&current));
    release();
    assert!(!previous.exists()); assert!(current.is_file()); assert_eq!(catalogs().len(),1);
}

#[test]
fn new_bundle_does_not_read_an_unrelated_fence_pending_current_or_frame_sidecar() {
    let f=Fixture::new();
    let mut bundle_progress = bundles::Progress::default(); f.read(0,0,true);
    let register=|monitor| {
        let (summary,row,_)=handoff_fixture(&f,MonitorId(monitor));
        f.handle.register_video(&summary,&[row],0).unwrap_or_else(|e| panic!("{e}"));
        let root=f.handle.0.root.join(format!("bundles/{monitor}-1"));
        let mut current:serde_json::Value=read_json(&root.join("CURRENT.json")).unwrap();
        current["fence"]=serde_json::json!(i64::MAX);
        fs::write(root.join("CURRENT.json"),serde_json::to_vec(&current).unwrap()).unwrap();root
    };
    let first=register(1); let snapshot=f.handle.snapshot(false).unwrap();
    assert!(bundles::process(&f.handle,&snapshot, snapshot.generation, &mut bundle_progress).unwrap().pending());
    bundles::finish_pass(&f.handle,true).unwrap();
    // Any unrelated CURRENT/provenance/MP4 access now fails. Only its bounded
    // pending descriptor may be observed while a new bundle arrives.
    fs::write(first.join("CURRENT.json"),b"invalid fixture sentinel").unwrap();
    let second=register(2);let snapshot=f.handle.snapshot(false).unwrap();
    assert!(bundles::process(&f.handle,&snapshot, snapshot.generation, &mut bundle_progress).unwrap().pending());
    assert!(second.join("CURRENT.json").exists());
    assert!(f.handle.0.root.join("pending-video/1-1-h").is_file());
    assert!(f.handle.0.root.join("pending-video/2-1-h").is_file());
}

#[test]
fn late_event_without_new_bundle_ingests_before_selection_and_visits_current_candidate() {
    let f=Fixture::new();
    let mut bundle_progress = bundles::Progress::default();f.read(0,0,true);
    let (summary,row,_)=handoff_fixture(&f,MonitorId(1));
    f.handle.register_video(&summary,&[row],0).unwrap_or_else(|e| panic!("{e}"));
    let root=f.handle.0.root.join("bundles/1-1");
    let mut current:serde_json::Value=read_json(&root.join("CURRENT.json")).unwrap();
    current["fence"]=serde_json::json!(i64::MAX);
    fs::write(root.join("CURRENT.json"),serde_json::to_vec(&current).unwrap()).unwrap();
    let snapshot=f.handle.snapshot(false).unwrap();
    assert!(bundles::process(&f.handle,&snapshot, snapshot.generation, &mut bundle_progress).unwrap().pending());
    bundles::finish_pass(&f.handle,true).unwrap();
    assert!(!bundles::dirty_pending(&f.handle).unwrap());
    fs::write(root.join("CURRENT.json"),b"current selector fixture sentinel").unwrap();
    f.event(50,150);f.read(160,160,false);
    let snapshot=f.handle.snapshot(false).unwrap();
    assert!(bundles::process(&f.handle,&snapshot, snapshot.generation, &mut bundle_progress).is_err(),
        "new evidence alone must route the affected CURRENT; waiting for a media consumer would miss this sentinel");
}

#[test]
fn committed_impact_dispatch_keeps_adoption_pending_until_dirty_publication() {
    let f=Fixture::new();
    let mut bundle_progress = bundles::Progress::default();f.read(0,0,true);
    assert_eq!(f.handle.image_permission(&frame(1,10)).unwrap(),Permission::Decided(true));
    let (summary,row,_)=handoff_fixture(&f,MonitorId(1));
    f.handle.register_video(&summary,&[row],0).unwrap_or_else(|e| panic!("{e}"));
    let bundle=f.handle.0.root.join("bundles/1-1");
    let mut current:serde_json::Value=read_json(&bundle.join("CURRENT.json")).unwrap();
    current["fence"]=serde_json::json!(i64::MAX);
    fs::write(bundle.join("CURRENT.json"),serde_json::to_vec(&current).unwrap()).unwrap();
    let baseline=f.handle.snapshot(false).unwrap();
    assert!(bundles::process(&f.handle,&baseline,baseline.generation, &mut bundle_progress).unwrap().pending());
    bundles::finish_pass(&f.handle,true).unwrap();
    assert!(!bundles::dirty_pending(&f.handle).unwrap());
    let before=f.handle.observe(&f.policy).unwrap();
    f.event(50,150);f.read(160,160,false);
    let (entered,waiting)=std::sync::mpsc::sync_channel(0);
    let (resume,next)=std::sync::mpsc::sync_channel(0);
    f.handle.0.history.fixture_dispatch_gate(entered,next);
    thread::scope(|scope| {
        let handle=&f.handle;
        let build=scope.spawn(move || handle.snapshot(false).unwrap().prepare_history());
        waiting.recv_timeout(Duration::from_secs(8)).expect("coherent RootView published before committed impact dispatch");
        assert!(!bundles::dirty_pending(&f.handle).unwrap(),"no marker can be consumed under the preceding public root");
        let held=f.handle.snapshot(false).unwrap();
        let pending=held.prepare_history().unwrap();
        assert!(pending.history,"closing/adoption cannot succeed in the RootView-to-dispatch window");
        resume.send(()).unwrap();build.join().unwrap().unwrap();
        assert!(bundles::dirty_pending(&f.handle).unwrap());
        assert!(PendingProof { observed:before.revisions,wait:pending }.ready(f.handle.observe(&f.policy).unwrap()));
    });
}

#[test]
fn post_adoption_unwind_releases_the_real_reservation_and_retains_committed_builder() {
    let f=Fixture::new();f.read(0,0,true);
    f.handle.0.history.fixture_unwind_after_adoption();
    let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.handle.image_permission(&frame(1,10))));
    assert!(result.is_err());
    assert_eq!(f.handle.0.history.fixture_failure_state(),(true,false,true));
    assert!(f.handle.0.root.join("history-cache/ROOT.json").is_file());
    assert!(f.handle.0.worker.fault_outcome().error.is_some());
    assert!(f.handle.0.worker.stop_requested());
    assert_eq!(f.handle.image_permission(&frame(2,10)).unwrap(), Permission::Decided(false),
        "public Stop handling denies the source instead of leaving an eternal Pending reservation");
    assert!(!f.handle.image_withdrawn(frame(2,10).id).unwrap(), "Stop denial alone is not a permanent source withdrawal");
    assert!(f.handle.snapshot(false).is_err(), "the failed internal repair cannot acquire a new snapshot");
}

fn append_png_provenance(f: &Fixture, row: serde_json::Value) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().create(true).append(true)
        .open(f.root.join("raw/image_provenance.jsonl")).unwrap();
    serde_json::to_writer(&mut file, &row).unwrap(); file.write_all(b"\n").unwrap(); file.sync_all().unwrap();
}
fn png_occurrence(sequence: u64, file: &str, source: i64) -> serde_json::Value {
    serde_json::json!({"seq":sequence,"file":file,"capture_source":"ordinary",
        "frame_id":frame(sequence,source).id,"admission_epoch":1,"source_t_us":source,
        "source_uncertainty_us":0,"approval_generation":1,"published":false})
}
#[test]
fn png_suffix_keeps_later_shared_protector_then_removes_digest_after_all_withdrawals() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let file = format!("raw/images/{}.png", "c".repeat(64));
    fs::write(f.root.join(&file), b"png fixture").unwrap();
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let mut progress = ImageProgress::default(); let mut inventory = Vec::new();
    f.handle.correct_images(&mut inventory,&mut progress,1).unwrap();
    assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), 1,
        "actual occurrence reduction creates exactly one private directory");
    assert!(fs::read_dir(f.handle.0.root.join("snapshots")).unwrap().next().is_none(),
        "successful occurrence reduction drops its owned directory");
    assert_eq!(progress.sequence(),1);
    // Same digest, new occurrence without any change to admission revisions.
    let revisions = f.handle.revisions(&f.policy);
    append_png_provenance(&f,png_occurrence(2,&file,60));
    assert_eq!(revisions,f.handle.revisions(&f.policy));
    f.handle.withdraw_capture(frame(1,50).id).unwrap();
    f.handle.correct_images(&mut inventory,&mut progress,2).unwrap();
    assert!(f.root.join(&file).exists(), "ingest all new protectors before reducing a digest");
    f.handle.withdraw_capture(frame(2,60).id).unwrap();
    f.handle.correct_images(&mut inventory,&mut progress,2).unwrap();
    assert!(!f.root.join(&file).exists(), "old Allowed bits cannot protect a now-rejected digest");
    assert_eq!(progress.sequence(),2);
}
#[test]
fn png_legacy_elevated_success_protects_but_unsuccessful_intent_does_not() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let kept = format!("raw/images/{}.png", "d".repeat(64));
    let removed = format!("raw/images/{}.png", "e".repeat(64));
    for file in [&kept,&removed] { fs::write(f.root.join(file),b"fixture").unwrap(); }
    append_png_provenance(&f,png_occurrence(1,&kept,50));
    append_png_provenance(&f,png_occurrence(2,&removed,50));
    // Legacy elevated shape deliberately lacks ordinary-only fields.
    append_png_provenance(&f,serde_json::json!({"seq":3,"file":kept,"capture_source":"elevated","published":true}));
    append_png_provenance(&f,serde_json::json!({"seq":4,"file":removed,"capture_source":"elevated","published":false}));
    f.handle.withdraw_capture(frame(1,50).id).unwrap();
    f.handle.withdraw_capture(frame(2,50).id).unwrap();
    f.handle.correct_images(&mut Vec::new(),&mut ImageProgress::default(),4).unwrap();
    assert!(f.root.join(kept).exists()); assert!(!f.root.join(removed).exists());
}
#[test]
fn png_epoch_arrival_revisits_pending_without_treating_registration_as_permission() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let file = format!("raw/images/{}.png", "f".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap(); fs::write(f.root.join(&file),b"fixture").unwrap();
    let mut row = png_occurrence(1,&file,150); row["admission_epoch"] = 2.into();
    append_png_provenance(&f,row);
    let mut progress = ImageProgress::default();
    assert!(matches!(f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap(),ImageCorrection::Pending(_)));
    assert!(f.root.join(&file).exists());
    assert!(!f.handle.image_withdrawn(frame(1,150).id).unwrap());
    f.handle.epoch(f.receipt.boundary,SelectedSourceKind::Ordinary,Some(SessionTimeUs(100))).unwrap_or_else(|error| panic!("{error}"));
    let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100), ..f.receipt.boundary };
    f.handle.epoch(opening,SelectedSourceKind::Ordinary,Some(SessionTimeUs(200))).unwrap_or_else(|error| panic!("{error}"));
    // No evidence admits epoch2. Registration is readiness, never permission.
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(f.handle.image_withdrawn(frame(1,150).id).unwrap());
    assert!(!f.root.join(&file).exists());
}
#[test]
fn png_cursor_rejects_truncated_committed_suffix_without_advancing_it() {
    use std::io::Write;
    let f = Fixture::new(); f.read(0,0,true);
    let file = format!("raw/images/{}.png", "a".repeat(64));
    append_png_provenance(&f,serde_json::json!({"seq":1,"file":file,"capture_source":"elevated","published":true}));
    let mut progress = ImageProgress::default();
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    let mut output = fs::OpenOptions::new().append(true).open(f.root.join("raw/image_provenance.jsonl")).unwrap();
    output.write_all(b"{\"seq\":2").unwrap(); output.sync_all().unwrap();
    assert!(f.handle.correct_images(&mut Vec::new(),&mut progress,2).is_err());
    assert_eq!(progress.sequence(),1);
}

#[test]
fn real_png_worker_consumes_fast_and_dedup_provenance_without_revision_change() {
    use super::super::{readback::fixture_pixels, still_png::{Worker, Priority, Outcome}};
    use crate::package::metadata::{AttemptLayout, PngCounters};
    let f = Fixture::new(); f.read(0,0,true); f.read(1,1,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let layout = AttemptLayout::still_fixture(f.root.clone());
    let (inbox,_rows,mut worker) = Worker::new(1); worker.attach_live(f.policy.clone());
    assert_eq!(worker.fixture_correct_images(&f.handle.0.worker).unwrap_or_else(|error| panic!("{error}")),0);
    let mut counters = PngCounters::default();
    for sequence in 1..=2 {
        let before = f.handle.revisions(&f.policy);
        let mut pixels = fixture_pixels(1); // Identical pixels exercise the real dedup branch.
        pixels.metadata.source_t_us = SessionTimeUs(50);
        pixels.metadata.recv_t_us = SessionTimeUs(51);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        let ticket = inbox.request(pixels,Priority::BeforeSeen,true,None).unwrap();
        worker.fixture_step(&layout,&f.handle.0.worker,&mut counters);
        assert!(matches!(ticket.poll(),Some(Outcome::Saved { reused, .. }) if reused == (sequence == 2)));
        assert_eq!(before,f.handle.revisions(&f.policy));
        assert_eq!(worker.fixture_correct_images(&f.handle.0.worker).unwrap_or_else(|error| panic!("{error}")),sequence);
        assert!(f.handle.0.root.join(format!("png-occurrences/{sequence}/DEPENDENCY.json")).is_file());
        assert!(super::bundles::frame_links(&f.handle,frame(1,50).id).join(format!("png/{sequence}")).is_file());
    }
}
#[test]
fn new_png_suffix_does_not_read_unchanged_pending_metadata() {
    for count in [10_u64,100,1000] {
        let f = Fixture::new();
        let _disk = HealthyDisk::start(&f);
        let file = format!("raw/images/{}.png","a".repeat(64));
        for seq in 1..=count {
            let mut row = png_occurrence(seq,&file,50); row["admission_epoch"] = 2.into();
            append_png_provenance(&f,row);
        }
        let mut progress = ImageProgress::default();
        assert!(matches!(f.handle.correct_images(&mut Vec::new(),&mut progress,count).unwrap(),ImageCorrection::Pending(_)));
        let read = progress.pending_rows;
        let evaluated = progress.evaluated;
        let links = progress.digest_links;
        let unique = format!("raw/images/{}.png","b".repeat(64));
        append_png_provenance(&f,serde_json::json!({"seq":count+1,"file":unique,"capture_source":"elevated","published":true}));
        f.handle.correct_images(&mut Vec::new(),&mut progress,count+1).unwrap();
        assert_eq!(progress.pending_rows,read,"a new independent occurrence does not visit old pending rows");
        assert_eq!(progress.evaluated,evaluated+1);
        assert_eq!(progress.digest_links,links+1);
    }
}
#[test]
fn png_withdrawal_during_claim_preserves_recreated_dirty_name() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let file = format!("raw/images/{}.png","a".repeat(64));
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let mut progress = ImageProgress::default();
    progress.fixture_after_claim(|owner| owner.withdraw_capture(frame(1,50).id));
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(f.handle.0.root.join("dirty-png/1").exists(),"claim cleanup cannot erase a newly dispatched name");
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(!f.handle.images_dirty().unwrap());
}
#[test]
fn png_partial_link_failure_never_commits_ingestion_cursor() {
    let f = Fixture::new(); let file = format!("raw/images/{}.png","a".repeat(64));
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let mut progress = ImageProgress::default();
    progress.fixture_after_link(|_| Err(io::Error::other("fixture link boundary failure")));
    let error = f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap_err();
    assert_eq!(error.to_string(),"fixture link boundary failure");
    assert_eq!(progress.sequence(),0);
    assert!(f.handle.0.root.join("png-occurrences/1/DEPENDENCY.json").exists());
}
#[test]
fn png_epoch_dispatch_before_link_is_caught_by_new_occurrence_evaluation() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let snapshot = f.handle.snapshot(false).unwrap(); snapshot.prepare_history().unwrap();
    f.event(120,200); f.read(210,210,false);
    // Publish the real invalidation before any PNG dependency exists.
    let snapshot = f.handle.snapshot(false).unwrap(); snapshot.prepare_history().unwrap();
    let file = format!("raw/images/{}.png","a".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap(); fs::write(f.root.join(&file),b"fixture").unwrap();
    append_png_provenance(&f,png_occurrence(1,&file,150));
    let mut progress = ImageProgress::default();
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(f.handle.image_withdrawn(frame(1,150).id).unwrap());
    assert!(!f.root.join(file).exists());
    // The checked read at100 still proves the earlier source. The late
    // event at120 revokes150, not the previously confirmed interval.
    assert_eq!(f.handle.image_permission(&frame(2,50)).unwrap(), Permission::Decided(true));
}

#[test]
fn png_stop_after_deletion_reconciles_inventory_before_handoff() {
    use crate::package::metadata::ImageFile;
    let f = Fixture::new(); f.read(0,0,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let mut inventory = Vec::new();
    for (seq,digit) in [(1,'a'),(2,'b')] {
        let file = format!("raw/images/{}.png",digit.to_string().repeat(64));
        fs::write(f.root.join(&file),b"fixture").unwrap();
        inventory.push(ImageFile { file: file.clone(), bytes: 7, width: 1, height: 1 });
        append_png_provenance(&f,png_occurrence(seq,&file,50));
        f.handle.withdraw_capture(frame(seq,50).id).unwrap();
    }
    let mut progress = ImageProgress::default();
    progress.fixture_after_delete(|owner| owner.0.worker.request_stop());
    assert_eq!(f.handle.correct_images(&mut inventory,&mut progress,2).unwrap(),ImageCorrection::Stopped);
    assert_eq!(inventory.len(),1,"only the completed deletion is removed from inventory");
    assert!(f.root.join(&inventory[0].file).is_file());
    assert_eq!(fs::read_dir(f.root.join("raw/images")).unwrap().count(),1);
    assert!(!f.handle.0.worker.attempt_failed());
}
#[test]
fn accepted_png_is_revisited_by_actual_late_epoch_dispatch() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let file = format!("raw/images/{}.png","a".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap(); fs::write(f.root.join(&file),b"fixture").unwrap();
    append_png_provenance(&f,png_occurrence(1,&file,150));
    let mut progress = ImageProgress::default();
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(f.root.join(&file).exists()); assert!(!f.handle.image_withdrawn(frame(1,150).id).unwrap());
    // Settle any revision generated by initial artifact construction first.
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(!f.handle.images_dirty().unwrap());
    f.event(120,200); f.read(210,210,false);
    let snapshot = f.handle.snapshot(false).unwrap(); snapshot.prepare_history().unwrap();
    assert!(f.handle.images_dirty().unwrap(),"cache adoption must select already-linked PNG occurrences");
    f.handle.correct_images(&mut Vec::new(),&mut progress,1).unwrap();
    assert!(f.handle.image_withdrawn(frame(1,150).id).unwrap());
    assert!(!f.root.join(file).exists());
    // The checked read at100 still proves the earlier source. The late
    // event at120 revokes150, not the previously confirmed interval.
    assert_eq!(f.handle.image_permission(&frame(2,50)).unwrap(), Permission::Decided(true));
}
#[test]
fn new_bundle_skips_old_pending_rows_for_increasing_histories() {
    use crate::protocol::SegmentId;
    for count in [10_u32,100,1000] {
        let f = Fixture::new();
        let _disk = HealthyDisk::start(&f);
        f.read(0,0,true);
        let mut progress = bundles::Progress::default();
        let register = |segment: u32| {
            let (mut summary,mut row,original) = handoff_fixture(&f,MonitorId(1));
            summary.segment = SegmentId(segment);
            row.verified(SegmentId(segment),0,0,1_000);
            let target = f.root.join(crate::package::ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(segment) }.relative_uri());
            if target != original { fs::rename(original,target).unwrap(); }
            f.handle.register_video(&summary,&[row],0).unwrap_or_else(|e| panic!("{e}"));
            let current = f.handle.0.root.join(format!("bundles/1-{segment}/CURRENT.json"));
            let mut value: serde_json::Value = read_json(&current).unwrap(); value["fence"] = serde_json::json!(i64::MAX);
            fs::write(current,serde_json::to_vec(&value).unwrap()).unwrap();
        };
        let mut samples = Vec::with_capacity(count as usize);
        for segment in 1..=count {
            let started = Instant::now(); register(segment);
            samples.push(started.elapsed().as_micros());
        }
        performance_samples("bundle_register_metadata", count as usize, &mut samples);
        let started = Instant::now();
        let snapshot = f.handle.snapshot(false).unwrap();
        assert!(bundles::process(&f.handle,&snapshot,snapshot.generation,&mut progress).unwrap().pending());
        bundles::finish_pass(&f.handle,true).unwrap();
        performance_samples("bundle_initial_pending", count as usize, &mut [started.elapsed().as_micros()]);
        let before = progress.pending_rows;
        let started = Instant::now();
        register(count+1);
        let snapshot = f.handle.snapshot(false).unwrap();
        assert!(bundles::process(&f.handle,&snapshot,snapshot.generation,&mut progress).unwrap().pending());
        performance_samples("bundle_append_pending", count as usize, &mut [started.elapsed().as_micros()]);
        eprintln!("PERF history={count} pending_rows_before={before} pending_rows_after={}", progress.pending_rows);
        assert_eq!(progress.pending_rows,before,"new registration must not read old time-pending candidates");
    }
}

#[test]
fn clipped_live_artifact_matches_complete_sealed_reference_after_late_events() {
    let mut f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    assert_eq!(f.handle.image_permission(&frame(1,50)).unwrap(),Permission::Decided(true));
    f.event(20,200); f.read(210,210,false); f.read(250,250,true);
    f.handle.epoch(f.receipt.boundary,SelectedSourceKind::Ordinary,Some(SessionTimeUs(300))).unwrap_or_else(|error| panic!("{error}"));
    let snapshot = f.handle.snapshot(false).unwrap();
    let mut live = snapshot.history(&f.handle,AdmissionEpoch(1),SessionTimeUs(300),None).unwrap().ready().unwrap();
    let seal = f.journal.take().unwrap().seal().unwrap();
    let normalized = seal.normalize(f.receipt.clock,&f.root.join("sealed-reference.jsonl"),|| Ok(())).unwrap();
    let source = normalized.sources_checked(&f.root.join("sealed-source"),&|| Ok(())).unwrap();
    let ordered = source.resolve_checked(1,&f.root.join("sealed-ordered"),&|| Ok(())).unwrap();
    let span = Span::new(SessionTimeUs(0),SessionTimeUs(300)).unwrap();
    let mut reference = ordered.build_index_checked(1,span,&f.root.join("sealed.idx"),&|| Ok(())).unwrap();
    assert!(live.fixture_matches_index(1,&mut reference,span,&|| Ok(())).unwrap());
}

#[test]
fn old_snapshot_refreshes_after_lifecycle_only_change_before_lookup_or_reservation() {
    for race_before_reserve in [false, true] {
        let f = Fixture::new(); f.read(0, 0, true);
        let old = f.handle.snapshot(false).unwrap();
        let mut initial = old.history(&f.handle, AdmissionEpoch(1), old.fence, None).unwrap().ready().unwrap();
        assert!(initial.permits_capture(1, SelectedSourceKind::Ordinary,
            Bounds::new(SessionTimeUs(50), SessionTimeUs(50)).unwrap(), &|| Ok(())).unwrap());
        drop(initial);
        let before = f.handle.0.history.metrics();
        let handle = f.handle.clone(); let boundary = f.receipt.boundary;
        let close = move || {
            handle.epoch(boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap_or_else(|error| panic!("{error}"));
            assert!(!handle.snapshot(false).unwrap().prepare_history().unwrap().pending());
        };
        if race_before_reserve {
            // Force the old RootView lookup to miss, then publish the newer
            // lifecycle authority between that lookup and reservation.
            f.handle.0.history.fixture_evict();
            f.handle.0.history.fixture_before_reserve(close);
        } else { close(); }
        let mut current = old.history(&f.handle, AdmissionEpoch(1), old.fence, None).unwrap().ready().unwrap();
        assert!(current.permits_capture(1, SelectedSourceKind::Ordinary,
            Bounds::new(SessionTimeUs(50), SessionTimeUs(50)).unwrap(), &|| Ok(())).unwrap());
        assert!(!current.permits_capture(1, SelectedSourceKind::Ordinary,
            Bounds::new(SessionTimeUs(150), SessionTimeUs(150)).unwrap(), &|| Ok(())).unwrap());
        let after = f.handle.0.history.metrics();
        assert_eq!(after.normalized, before.normalized, "no new raw evidence was supplied");
        assert_eq!(after.indexes, before.indexes + 1);
        assert!(!f.handle.0.worker.attempt_failed());
    }
}


// Wall-clock samples are separate from synthetic evidence timestamps. All
// measurements include real journal/index IO; fixture construction is excluded.
fn performance_samples(phase: &str, size: usize, samples: &mut [u128]) {
    #[cfg(feature = "dev-log")]
    {
        crate::devlog::devlog!("history_probe", "phase={phase} history={size} sink=fixture_file");
        super::super::video_diagnostics::fixture_flush();
    }
    samples.sort_unstable();
    let n = samples.len(); assert!(n > 0);
    eprintln!("PERF phase={phase} history={size} n={n} total_us={} p50_us={} p95_us={} max_us={}",
        samples.iter().sum::<u128>(), samples[(n - 1) / 2], samples[(95 * n).div_ceil(100) - 1], samples[n - 1]);
}

#[test]
#[ignore = "manual disk history performance matrix; enable -Stress"]
fn history_performance_stress_matrix() {
    #[cfg(feature = "dev-log")]
    {
        let mut outcome = Ok(());
        let log = crate::devlog::capture_fixture(|| {
            let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
            // Restore/read the sink and retain partial diagnostics even when a
            // correctness assertion fails; do not turn that failure into PASS.
            outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(history_performance_samples));
        });
        // Include the bounded owner summaries and real fixture-file log_io in
        // the user's native stage log, not just an otherwise discarded TLS sample.
        eprintln!("{log}");
        if let Err(payload) = outcome { std::panic::resume_unwind(payload); }
    }
    #[cfg(not(feature = "dev-log"))]
    history_performance_samples();
}
fn history_performance_samples() {
    eprintln!("PERF history_diagnostics dev_log={} sink={} counters={}", cfg!(feature = "dev-log"),
        if cfg!(feature = "dev-log") { "fixture_file" } else { "disabled" },
        if cfg!(feature = "dev-log") { "owner_timing" } else { "NA" });
    for size in [10_usize, 100, 1000, 5000] {
        let mut f = Fixture::new();
        let _disk = HealthyDisk::start(&f);
        let started = Instant::now();
        for i in 0..size { let at = (i as i64) * 100; f.read(at, at, true); }
        performance_samples("feed", size, &mut [started.elapsed().as_micros()]);
        let started = Instant::now();
        assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
        performance_samples("cold_permission", size, &mut [started.elapsed().as_micros()]);
        let warm = f.handle.0.history.metrics();
        let ops = f.handle.0.history.operation_counts();
        let recorder = f.journal.as_ref().unwrap().recorder();
        assert_eq!(warm.normalized, size as u64);
        assert_eq!(ops.delta_file_opens, 1, "same-partition batch reuses its open writer");
        assert_eq!((warm.head_loads, warm.head_spills, warm.head_delta_syncs), (3, 3, 3),
            "one registration, one ordered ingestion and one proof; not one spill per raw read");
        assert_eq!(warm.head_mutations, size as u64 + 2, "every raw change still mutates its Head");
        eprintln!("PERF history={size} head_loads={} head_mutations={} head_spills={} head_delta_syncs={}",
            warm.head_loads, warm.head_mutations, warm.head_spills, warm.head_delta_syncs);
        // Attach the exact epoch descriptor after the cold index becomes resident.
        assert_eq!(f.handle.image_permission(&frame(1999, 10)).unwrap(), Permission::Decided(true));
        let flush_warm = recorder.snapshot_counts();
        let metadata_warm = f.handle.0.history.metadata_counts();
        let epoch_reads_warm = f.handle.0.epoch_reads.load(Ordering::Relaxed);
        let epoch_reuses_warm = f.handle.0.epoch_reuses.load(Ordering::Relaxed);
        let directories_warm = f.handle.0.snapshot_directories.load(Ordering::Relaxed);
        let mut samples = Vec::with_capacity(1000);
        for seq in 2..1002 {
            let started = Instant::now();
            // Exercise the actual video permission entry point, sharing the PNG index.
            assert_eq!(super::super::video::fixture_source_permission(&f.policy, &frame(seq, 10)).unwrap(), Some(true));
            samples.push(started.elapsed().as_micros());
        }
        performance_samples("warm_video_permission", size, &mut samples);
        samples.clear();
        for seq in 2000..3000 {
            let started = Instant::now();
            // Explicitly exercise historical lookup even if video's current-source
            // shortcut can answer without consulting the index.
            assert_eq!(f.handle.image_permission(&frame(seq, 10)).unwrap(), Permission::Decided(true));
            samples.push(started.elapsed().as_micros());
        }
        performance_samples("warm_history_permission", size, &mut samples);
        let metadata_after = f.handle.0.history.metadata_counts();
        let epoch_reads_after = f.handle.0.epoch_reads.load(Ordering::Relaxed);
        let epoch_reuses_after = f.handle.0.epoch_reuses.load(Ordering::Relaxed);
        assert_eq!(metadata_after.0, metadata_warm.0, "resident same-ROOT queries do not read Head files");
        assert_eq!(epoch_reads_after, epoch_reads_warm, "stable registration queries do not read epoch files");
        assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), directories_warm,
            "read-only permission snapshots do not create private directories");
        eprintln!("PERF history={size} warm_snapshot_directories={}",
            f.handle.0.snapshot_directories.load(Ordering::Relaxed) - directories_warm);
        eprintln!("PERF history={size} warm_head_reads={} warm_head_reuses={} warm_epoch_reads={} warm_epoch_reuses={}",
            metadata_after.0 - metadata_warm.0, metadata_after.1 - metadata_warm.1,
            epoch_reads_after - epoch_reads_warm, epoch_reuses_after - epoch_reuses_warm);
        let unchanged = f.handle.0.history.metrics();
        assert_eq!(unchanged.normalized, warm.normalized);
        assert_eq!(unchanged.indexes, warm.indexes);
        assert_eq!((unchanged.head_loads, unchanged.head_mutations, unchanged.head_spills, unchanged.head_delta_syncs),
            (warm.head_loads, warm.head_mutations, warm.head_spills, warm.head_delta_syncs));
        let after = f.handle.0.history.operation_counts();
        assert_eq!(after.source_read, ops.source_read);
        assert_eq!(after.replayed, ops.replayed);
        assert_eq!(after.old_resolved_read, ops.old_resolved_read);
        assert!(unchanged.resident <= 32 && unchanged.leases <= 66);
        let flush_unchanged = recorder.snapshot_counts();
        assert_eq!(flush_unchanged.0, flush_warm.0, "unchanged evidence needs no additional OS flush");
        assert!(flush_unchanged.1 > flush_warm.1);
        eprintln!("PERF history={size} warm_os_flushes={} warm_durable_reuses={}",
            flush_unchanged.0 - flush_warm.0, flush_unchanged.1 - flush_warm.1);
        let tail = (size as i64) * 100;
        let started = Instant::now(); f.read(tail, tail, true);
        assert_eq!(f.handle.image_permission(&frame(1002, 10)).unwrap(), Permission::Decided(true));
        performance_samples("append_one_and_permission", size, &mut [started.elapsed().as_micros()]);
        let appended = f.handle.0.history.metrics();
        assert_eq!(recorder.snapshot_counts().0, flush_unchanged.0 + 1, "new evidence still needs durable confirmation");
        assert_eq!(appended.normalized, warm.normalized + 1);
        assert_eq!(appended.indexes, warm.indexes);
        eprintln!("PERF history={size} operations_cold={ops:?} operations_tail={:?}", f.handle.0.history.operation_counts());
        // Force a real invalidation, then compare the entire closed span with
        // the complete sealed reference. Fast lookups cannot pass by ignoring it.
        let started = Instant::now();
        f.event(tail + 20, tail + 100); f.read(tail + 110, tail + 110, false);
        assert_eq!(f.handle.image_permission(&frame(1003, tail + 50)).unwrap(), Permission::Decided(false));
        assert_eq!(f.handle.image_permission(&frame(1004, 10)).unwrap(), Permission::Decided(true));
        performance_samples("late_invalidation", size, &mut [started.elapsed().as_micros()]);
        let end = SessionTimeUs(tail + 200);
        f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(end)).unwrap_or_else(|e| panic!("{e}"));
        let started = Instant::now();
        let snapshot = f.handle.snapshot(false).unwrap();
        let mut live = snapshot.history(&f.handle, AdmissionEpoch(1), end, None).unwrap().ready().unwrap();
        let seal = f.journal.take().unwrap().seal().unwrap();
        let normalized = seal.normalize(f.receipt.clock, &f.root.join("perf-reference.jsonl"), || Ok(())).unwrap();
        let source = normalized.sources_checked(&f.root.join("perf-source"), &|| Ok(())).unwrap();
        let ordered = source.resolve_checked(1, &f.root.join("perf-ordered"), &|| Ok(())).unwrap();
        let span = Span::new(SessionTimeUs(0), end).unwrap();
        let mut reference = ordered.build_index_checked(1, span, &f.root.join("perf.idx"), &|| Ok(())).unwrap();
        assert!(live.fixture_matches_index(1, &mut reference, span, &|| Ok(())).unwrap());
        performance_samples("full_reference_check", size, &mut [started.elapsed().as_micros()]);
    }
}

#[cfg(feature = "dev-log")]
#[test]
fn history_diagnostics_report_real_operations_without_changing_permission() {
    let log = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        let f = Fixture::new();
        let _disk = HealthyDisk::start(&f);
        f.read(0, 0, true); f.read(100, 100, true);
        assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
        f.read(200, 200, true);
        assert_eq!(f.handle.image_permission(&frame(2, 10)).unwrap(), Permission::Decided(true));
        assert_eq!(f.handle.0.history.metrics().normalized, 3);
    });
    assert!(log.contains("history_change=3/0/0"));
    assert!(!log.contains("history_snapshot_directory="), "read-only history does not create snapshot work");
    for stage in ["head_prepare=", "head_load=", "head_mutation=", "head_spill=", "head_finish=",
        "head_delta_sync=", "head_durable_write=", "head_catalog=", "history_epoch_read=",
        "history_head_read=", "history_domain_read=", "history_positive_query=", "permission_capture_query="] {
        assert!(log.contains(stage), "missing observed stage {stage}: {log}");
    }
}

#[test]
fn one_epoch_raw_batch_retains_every_read_with_constant_head_spills() {
    for count in [1_u64, 32, 256] {
        let f = Fixture::new(); let _disk = HealthyDisk::start(&f);
        for revision in 0..count { let at = revision as i64 * 100; f.read(at, at, true); }
        assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
        let counts = f.handle.0.history.metrics();
        assert_eq!(counts.normalized, count);
        assert_eq!(counts.head_mutations, count + 2);
        assert_eq!((counts.head_loads, counts.head_spills, counts.head_delta_syncs), (3, 3, 3));
    }
}

#[test]
fn interleaved_epochs_global_loss_and_unknown_timing_match_sealed_reference() {
    let mut f = Fixture::new(); let _disk = HealthyDisk::start(&f);
    let second = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100) };
    f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap_or_else(|e| panic!("{e}"));
    f.handle.epoch(second, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
    let capture = Capture { clock: f.receipt.clock, recorder: f.journal.as_ref().unwrap().recorder() };
    let read = |epoch: u64, at: i64, start: i64| capture.append(QpcTick(at), Source::Snapshot {
        read: Read { clock: f.receipt.clock, before: QpcTick(at), after: QpcTick(at) }, admission: epoch,
        permission: Some(Bounds::new(SessionTimeUs(start), SessionTimeUs(at)).unwrap()), generation: Some(epoch),
    });
    read(1, 0, 0); read(2, 100, 100);
    let initial = f.handle.snapshot(false).unwrap();
    for epoch in [1, 2] { drop(initial.history(&f.handle, AdmissionEpoch(epoch), SessionTimeUs(200), None).unwrap().ready().unwrap()); }
    // Alternate target epochs within one new raw suffix, then invalidate both
    // using the real footprint/domain routing. Later stable reads cannot undo it.
    read(1, 110, 0); read(2, 120, 100); read(1, 130, 0);
    capture.append(QpcTick(140), Source::Loss { first: QpcTick(10), count: 2 });
    read(1, 150, 0); read(2, 160, 100);
    capture.append(QpcTick(170), Source::Transition { foreground: true, source_tick: None, anchor: None, bounds: None });
    read(2, 180, 100); read(1, 190, 0);
    capture.append(QpcTick(200), Source::Transition { foreground: true, source_tick: None, anchor: None,
        bounds: Some((QpcTick(50), QpcTick(50))) });
    read(2, 210, 100);
    f.handle.epoch(second, SelectedSourceKind::Ordinary, Some(SessionTimeUs(300))).unwrap_or_else(|e| panic!("{e}"));
    let snapshot = f.handle.snapshot(false).unwrap();
    let mut live = Vec::new();
    for epoch in [1, 2] { live.push(snapshot.history(&f.handle, AdmissionEpoch(epoch), SessionTimeUs(300), None).unwrap().ready().unwrap()); }
    assert_eq!(f.handle.0.history.metrics().normalized, 13);
    let seal = f.journal.take().unwrap().seal().unwrap();
    let normalized = seal.normalize(f.receipt.clock, &f.root.join("interleaved-reference.jsonl"), || Ok(())).unwrap();
    let source = normalized.sources_checked(&f.root.join("interleaved-source"), &|| Ok(())).unwrap();
    for (offset, (epoch, start, end)) in [(1_u64, 0, 100), (2, 100, 300)].into_iter().enumerate() {
        let ordered = source.resolve_checked(epoch, &f.root.join(format!("interleaved-order-{epoch}")), &|| Ok(())).unwrap();
        let span = Span::new(SessionTimeUs(start), SessionTimeUs(end)).unwrap();
        let mut reference = ordered.build_index_checked(epoch, span, &f.root.join(format!("interleaved-{epoch}.idx")), &|| Ok(())).unwrap();
        assert!(live[offset].fixture_matches_index(epoch, &mut reference, span, &|| Ok(())).unwrap());
    }
}

#[test]
fn positive_capture_result_is_bound_to_query_and_checks_current_lifecycle() {
    let f = Fixture::new(); let _disk = HealthyDisk::start(&f);
    f.read(0, 0, true); f.read(100, 100, true);
    let initial = f.handle.snapshot(false).unwrap();
    drop(initial.history(&f.handle, AdmissionEpoch(1), initial.fence, None).unwrap().ready().unwrap());
    f.read(200, 200, true); // Retained Exact index becomes PositiveOnly.
    let snapshot = f.handle.snapshot(true).unwrap();
    let bounds = Bounds::new(SessionTimeUs(10), SessionTimeUs(10)).unwrap();
    let cache::Lookup::Ready(mut history) = snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, Some(bounds)).unwrap()
        else { panic!("stable retained permission must be ready"); };
    let id = frame(1, 10).id;
    assert!(history.permits_capture(1, SelectedSourceKind::Ordinary, bounds, id, &|| snapshot.check()).unwrap());
    // These are the old History outcomes, not a wildcard positive shortcut.
    let outside = Bounds::new(SessionTimeUs(-1), SessionTimeUs(10)).unwrap();
    assert!(!history.permits_capture(1, SelectedSourceKind::Ordinary, outside, id, &|| snapshot.check()).unwrap());
    assert!(history.permits_capture(2, SelectedSourceKind::Ordinary, bounds, id, &|| snapshot.check()).is_err());
    assert!(history.permits_capture(1, SelectedSourceKind::Elevated, bounds, id, &|| snapshot.check()).is_err());
    assert!(history.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds { earliest: SessionTimeUs(11), latest: SessionTimeUs(10) }, id, &|| snapshot.check()).is_err());
    assert_eq!(history.permits_capture(1, SelectedSourceKind::Ordinary, bounds, id,
        &|| Err(io::Error::new(io::ErrorKind::Interrupted, "cancel after positive proof"))).unwrap_err().kind(), io::ErrorKind::Interrupted);
    f.handle.0.cancel.store(true, Ordering::Release);
    assert!(history.permits_capture(1, SelectedSourceKind::Ordinary, bounds, id, &|| snapshot.check()).is_err());
    f.handle.0.cancel.store(false, Ordering::Release);
    f.handle.0.worker.request_stop();
    assert_eq!(history.permits_capture(1, SelectedSourceKind::Ordinary, bounds, id,
        &|| snapshot.check()).unwrap_err().kind(), io::ErrorKind::Interrupted);
}

#[test]
fn late_event_settled_by_an_accepted_read_keeps_capture_allowed() {
    // The source-10 transition precedes the accepted read at 100, whose
    // continuous grant starts at 0. That read settles the transition as Allowed.
    late_capture_result_matches_sealed_reference(10, 20, true);
}

#[test]
fn positive_capture_result_does_not_authorize_a_new_late_evidence_history() {
    // Source 110 follows the last allowed read at 100. The first later read is
    // Unknown, so neither that read nor the new grant starting at 300 can
    // authorize source 120. This genuinely invalidates an earlier positive view.
    late_capture_result_matches_sealed_reference(110, 120, false);
}

fn late_capture_result_matches_sealed_reference(event_source: i64, capture_source: i64, allowed: bool) {
    let mut f = Fixture::new(); let _disk = HealthyDisk::start(&f);
    f.read(0, 0, true);
    assert_eq!(f.handle.image_permission(&frame(1, capture_source)).unwrap(), Permission::Decided(true));
    f.read(100, 100, true);
    assert_eq!(f.handle.image_permission(&frame(2, capture_source)).unwrap(), Permission::Decided(true));
    f.event(event_source, 200); f.read(210, 210, false); f.read(300, 300, true);
    let changed = frame(3, capture_source);
    assert_eq!(f.handle.image_permission(&changed).unwrap(), Permission::Decided(allowed));
    assert_eq!(f.handle.image_withdrawn(changed.id).unwrap(), !allowed);
    f.read(400, 400, true);
    // A stable suffix cannot restore a denied source; for the allowed case it
    // must not invent a withdrawal either. Exercise both fresh and reused IDs.
    assert_eq!(f.handle.image_permission(&frame(4, capture_source)).unwrap(), Permission::Decided(allowed));
    assert_eq!(f.handle.image_permission(&changed).unwrap(), Permission::Decided(allowed));
    assert_eq!(f.handle.image_withdrawn(changed.id).unwrap(), !allowed);
    let end = SessionTimeUs(500);
    f.handle.epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(end)).unwrap_or_else(|error| panic!("{error}"));
    let snapshot = f.handle.snapshot(false).unwrap();
    let mut live = snapshot.history(&f.handle, AdmissionEpoch(1), end, None).unwrap().ready().unwrap();
    let seal = f.journal.take().unwrap().seal().unwrap();
    let normalized = seal.normalize(f.receipt.clock, &f.root.join("capture-proof-reference.jsonl"), || Ok(())).unwrap();
    let source = normalized.sources_checked(&f.root.join("capture-proof-source"), &|| Ok(())).unwrap();
    let ordered = source.resolve_checked(1, &f.root.join("capture-proof-order"), &|| Ok(())).unwrap();
    let span = Span::new(SessionTimeUs(0), end).unwrap();
    let mut reference = ordered.build_index_checked(1, span, &f.root.join("capture-proof-reference.idx"), &|| Ok(())).unwrap();
    let bounds = Bounds::new(SessionTimeUs(capture_source), SessionTimeUs(capture_source)).unwrap();
    assert_eq!(reference.permits_capture(bounds).unwrap(), allowed, "complete sealed evidence determines the expected decision");
    assert_eq!(live.permits_capture(1, SelectedSourceKind::Ordinary, bounds, &|| Ok(())).unwrap(), allowed);
    assert!(live.fixture_matches_index(1, &mut reference, span, &|| Ok(())).unwrap());
}

#[cfg(feature = "dev-log")]
#[test]
fn positive_capture_query_executes_once_on_builder_and_resident_paths() {
    // Do not attribute an earlier test's unowned TLS tail to this fixture.
    super::super::video_diagnostics::fixture_flush();
    fn count(log: &str, stage: &str) -> u64 {
        let prefix = format!("{stage}=");
        log.split_whitespace().filter_map(|word| word.strip_prefix(prefix.as_str()))
            .map(|value| value.split('/').next().unwrap().parse::<u64>().unwrap()).sum()
    }
    let f = Fixture::new(); let _disk = HealthyDisk::start(&f);
    f.read(0, 0, true); f.read(100, 100, true);
    let initial = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        assert_eq!(f.handle.image_permission(&frame(1, 10)).unwrap(), Permission::Decided(true));
    });
    assert_eq!(count(&initial, "history_positive_query"), 0);
    assert_eq!(count(&initial, "permission_capture_query"), 1, "rebuilt history has no positive proof");
    f.read(200, 200, true);
    let positive = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        assert_eq!(f.handle.image_permission(&frame(2, 10)).unwrap(), Permission::Decided(true));
        assert_eq!(f.handle.image_permission(&frame(3, 10)).unwrap(), Permission::Decided(true));
    });
    assert_eq!(count(&positive, "history_positive_query"), 2, "one builder query and one resident query");
    assert_eq!(count(&positive, "permission_capture_query"), 0, "callers consume the identical query proof");
    assert_eq!(count(&positive, "permission_capture_reuse"), 2);
    let cancellation = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        let snapshot = f.handle.snapshot(false).unwrap();
        let bounds = Bounds::new(SessionTimeUs(10), SessionTimeUs(10)).unwrap();
        let cache::Lookup::Ready(mut history) = snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, Some(bounds)).unwrap()
            else { panic!("stable positive proof must be ready"); };
        let cancel = || Err(io::Error::new(io::ErrorKind::Interrupted, "fixture consumer cancellation"));
        assert_eq!(history.permits_capture(1, SelectedSourceKind::Ordinary, bounds, frame(5, 10).id, &cancel)
            .unwrap_err().kind(), io::ErrorKind::Interrupted);
        let different = Bounds::new(SessionTimeUs(11), SessionTimeUs(11)).unwrap();
        assert_eq!(history.permits_capture(1, SelectedSourceKind::Ordinary, different, frame(6, 11).id, &cancel)
            .unwrap_err().kind(), io::ErrorKind::Interrupted);
    });
    for stage in ["permission_capture_reuse", "permission_capture_query"] {
        let prefix = format!("{stage}=");
        let metric = cancellation.split_whitespace().find_map(|word| word.strip_prefix(prefix.as_str())).unwrap();
        let (sample, interval) = metric.split_once('~').expect("maximum sample interval");
        assert_eq!(sample.rsplit(':').next().unwrap(), "0,0,1,0", "cancellation remains an error outcome: {cancellation}");
        let (begin, end) = interval.split_once(',').unwrap();
        assert!(begin.parse::<i128>().unwrap() <= end.parse::<i128>().unwrap());
    }
    // A request without a positive bound creates no proof even on a resident hit.
    let exact = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        let snapshot = f.handle.snapshot(false).unwrap();
        drop(snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, None).unwrap().ready().unwrap());
        assert_eq!(f.handle.image_permission(&frame(4, 10)).unwrap(), Permission::Decided(true));
    });
    assert_eq!(count(&exact, "permission_capture_reuse"), 0);
    assert_eq!(count(&exact, "permission_capture_query"), 1, "Exact retained history still checks its requested bounds");
    f.read(300, 300, true);
    let file = format!("raw/images/{}.png", "a".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap(); fs::write(f.root.join(&file), b"fixture").unwrap();
    append_png_provenance(&f, png_occurrence(1, &file, 10));
    let occurrence = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        assert_eq!(f.handle.correct_images(&mut Vec::new(), &mut ImageProgress::default(), 1).unwrap(), ImageCorrection::Complete);
    });
    assert!(f.root.join(&file).exists());
    assert_eq!(count(&occurrence, "history_positive_query"), 1);
    assert_eq!(count(&occurrence, "permission_capture_query"), 0);
    assert_eq!(count(&occurrence, "permission_capture_reuse"), 1, "PNG occurrence consumes the same proven query");
}

#[test]
fn resident_metadata_avoids_repeated_reads_but_keeps_raw_durability_and_withdrawal() {
    let f = Fixture::new(); f.read(0, 0, true);
    for sequence in 1..=2 {
        assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true));
    }
    let heads = f.handle.0.history.metadata_counts();
    let epochs = f.handle.0.epoch_reads.load(Ordering::Relaxed);
    let reused = f.handle.0.epoch_reuses.load(Ordering::Relaxed);
    let recorder = f.journal.as_ref().unwrap().recorder();
    let flushes = recorder.snapshot_counts();
    for sequence in 3..=12 {
        assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true));
    }
    assert_eq!(f.handle.0.history.metadata_counts().0, heads.0);
    assert!(f.handle.0.history.metadata_counts().1 > heads.1);
    assert_eq!(f.handle.0.epoch_reads.load(Ordering::Relaxed), epochs);
    assert!(f.handle.0.epoch_reuses.load(Ordering::Relaxed) > reused);
    assert_eq!(recorder.snapshot_counts().0, flushes.0);
    f.event(5, 50); f.read(60, 60, false);
    assert_eq!(f.handle.image_permission(&frame(13, 10)).unwrap(), Permission::Decided(false));
    assert!(recorder.snapshot_counts().0 > flushes.0, "metadata is never a durable-prefix acknowledgement");
    assert!(f.handle.image_withdrawn(frame(13, 10).id).unwrap());
    f.read(100, 100, true);
    assert_eq!(f.handle.image_permission(&frame(13, 10)).unwrap(), Permission::Decided(false));
}

#[test]
fn resident_epoch_refreshes_on_registration_commit_and_keeps_exact_closed_max() {
    let f = Fixture::new(); f.read(0, 0, true);
    for sequence in 1..=2 { assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true)); }
    assert!(f.handle.read_epoch(AdmissionEpoch(1)).unwrap().end.is_none());
    let before = f.handle.0.history.metrics();
    let heads_before = f.handle.0.history.metadata_counts();
    let durable_before = f.journal.as_ref().unwrap().recorder().snapshot_counts();
    let generation_before = f.handle.registration_state().unwrap().0;
    let reader = f.handle.clone(); let boundary = f.receipt.boundary;
    *f.handle.0.epoch_lookup.lock().unwrap() = Some(Box::new(move || {
        reader.epoch(boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(i64::MAX))).unwrap_or_else(|e| panic!("{e}"));
    }));
    let reused = f.handle.0.epoch_reuses.load(Ordering::Relaxed);
    assert_eq!(f.handle.read_epoch(AdmissionEpoch(1)).unwrap().end, Some(SessionTimeUs(i64::MAX)));
    assert_eq!(f.handle.0.epoch_reuses.load(Ordering::Relaxed), reused, "changed registration rejects selected old metadata");
    assert_eq!(f.handle.registration_state().unwrap().0, generation_before + 1);
    assert_eq!(f.handle.image_permission(&frame(3, 10)).unwrap(), Permission::Decided(true));
    assert_eq!(f.handle.0.history.metrics().normalized, before.normalized, "registration-only change adds no raw evidence");
    assert_eq!(f.journal.as_ref().unwrap().recorder().snapshot_counts().0, durable_before.0,
        "unchanged raw prefix remains durably acknowledged");
    assert!(f.handle.0.history.metadata_counts().0 > heads_before.0,
        "old ROOT metadata must not bypass registration adoption and Head lookup");
    // The index span uses MAX for open and closed bounds; metadata must not.
    f.handle.read_epoch(AdmissionEpoch(1)).unwrap();
    let reads = f.handle.0.epoch_reads.load(Ordering::Relaxed);
    assert_eq!(f.handle.read_epoch(AdmissionEpoch(1)).unwrap().end, Some(SessionTimeUs(i64::MAX)));
    assert_eq!(f.handle.0.epoch_reads.load(Ordering::Relaxed), reads);
    let heads = f.handle.0.history.metadata_counts();
    assert_eq!(f.handle.image_permission(&frame(4, 10)).unwrap(), Permission::Decided(true));
    assert_eq!(f.handle.0.history.metadata_counts().0, heads.0, "new ROOT is reusable after adoption");
    assert_eq!(f.handle.0.epoch_reads.load(Ordering::Relaxed), reads);
}

#[test]
fn resident_epoch_does_not_hide_transfer_closure_failure_or_cancellation() {
    for mode in 0..4 {
        let f = Fixture::new(); f.read(0, 0, true);
        for sequence in 1..=2 { assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true)); }
        let reader = f.handle.clone();
        *f.handle.0.epoch_lookup.lock().unwrap() = Some(Box::new(move || {
            match mode {
                0 => reader.0.registration.lock().unwrap().in_flight = true,
                1 => reader.0.registration.lock().unwrap().closed = true,
                2 => reader.0.registration.lock().unwrap().failed = true,
                _ => reader.0.cancel.store(true, Ordering::Release),
            }
        }));
        let reads = f.handle.0.epoch_reads.load(Ordering::Relaxed);
        let reuses = f.handle.0.epoch_reuses.load(Ordering::Relaxed);
        let result = f.handle.read_epoch(AdmissionEpoch(1));
        if mode < 2 { assert!(result.is_ok()); assert_eq!(f.handle.0.epoch_reads.load(Ordering::Relaxed), reads + 1); }
        else { assert!(result.is_err()); }
        assert_eq!(f.handle.0.epoch_reuses.load(Ordering::Relaxed), reuses);
    }
}

#[test]
fn resident_epoch_is_bound_to_registration_clock_domain_and_resident_lifetime() {
    let f = Fixture::new(); f.read(0, 0, true);
    for sequence in 1..=2 { assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true)); }
    let generation = f.handle.registration_state().unwrap().0;
    let clock = f.receipt.clock;
    let epoch = f.handle.read_epoch(AdmissionEpoch(1)).unwrap();
    assert!(f.handle.0.history.registered_epoch(epoch.epoch, generation, clock).unwrap().is_some());
    assert!(f.handle.0.history.registered_epoch(epoch.epoch, generation + 1, clock).unwrap().is_none());
    assert!(f.handle.0.history.registered_epoch(epoch.epoch, generation, ClockOrigin { origin_qpc: QpcTick(1), ..clock }).unwrap().is_none());
    assert!(f.handle.0.history.registered_epoch(AdmissionEpoch(2), generation, clock).unwrap().is_none());
    // An incompatible caller cannot replace the original exact registration.
    f.handle.0.history.remember_epoch(Epoch { source: SelectedSourceKind::Elevated, ..epoch }, generation, clock).unwrap();
    f.handle.0.history.remember_epoch(Epoch { start: SessionTimeUs(1), ..epoch }, generation, clock).unwrap();
    assert_eq!(f.handle.0.history.registered_epoch(epoch.epoch, generation, clock).unwrap().unwrap().source, epoch.source);
    let snapshot = f.handle.snapshot(false).unwrap();
    let mut pinned = snapshot.history(&f.handle, epoch.epoch, snapshot.fence, None).unwrap().ready().unwrap();
    f.handle.0.history.fixture_evict();
    assert!(f.handle.0.history.registered_epoch(epoch.epoch, generation, clock).unwrap().is_none());
    assert!(pinned.permits_capture(1, SelectedSourceKind::Ordinary,
        Bounds::new(SessionTimeUs(10), SessionTimeUs(10)).unwrap(), &|| Ok(())).unwrap());
    assert_eq!(f.handle.image_permission(&frame(3, 10)).unwrap(), Permission::Decided(true));
}

#[test]
fn resident_head_rechecks_root_after_concurrent_late_publication() {
    let f = Fixture::new(); f.read(0, 0, true);
    for sequence in 1..=2 { assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true)); }
    let handle = f.handle.clone(); let clock = f.receipt.clock;
    f.handle.0.history.fixture_metadata_recheck(move || {
        Capture { clock, recorder: handle.0.evidence.clone() }.append(QpcTick(50),
            Source::Transition { foreground: true, source_tick: None, anchor: None,
                bounds: Some((QpcTick(5), QpcTick(5))) });
        assert_eq!(handle.image_permission(&frame(3, 10)).unwrap(), Permission::Decided(false));
    });
    assert_eq!(f.handle.image_permission(&frame(4, 10)).unwrap(), Permission::Decided(false));
    assert!(f.handle.image_withdrawn(frame(4, 10).id).unwrap(), "selected old metadata is not permission after ROOT changed");
}

#[test]
fn permission_and_history_snapshots_allocate_no_unused_directory() {
    let f = Fixture::new(); f.read(0, 0, true);
    for sequence in 1..=4 { assert_eq!(f.handle.image_permission(&frame(sequence, 10)).unwrap(), Permission::Decided(true)); }
    let snapshot = f.handle.snapshot(false).unwrap();
    let number = snapshot.number;
    assert!(!snapshot.directory.exists());
    drop(snapshot.history(&f.handle, AdmissionEpoch(1), snapshot.fence, None).unwrap().ready().unwrap());
    assert!(!snapshot.directory.exists());
    drop(snapshot);
    let next = f.handle.snapshot(true).unwrap();
    assert!(next.number > number, "unused path numbers still have unique ownership");
    let unused = next.directory.clone();
    f.handle.0.worker.request_stop();
    drop(next);
    assert!(!unused.exists(), "Stop does not materialize unused work");
    assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), 0);
    assert!(fs::read_dir(f.handle.0.root.join("snapshots")).unwrap().next().is_none());
}

#[test]
fn snapshot_directory_owns_only_successful_creation_and_cleans_partial_work() {
    let f = Fixture::new();
    let mut snapshot = f.handle.snapshot(false).unwrap();
    let foreign = snapshot.directory.clone();
    fs::create_dir(&foreign).unwrap(); fs::write(foreign.join("keep"), b"not owned").unwrap();
    assert_eq!(snapshot.prepare_directory().unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    drop(snapshot);
    assert_eq!(fs::read(foreign.join("keep")).unwrap(), b"not owned");
    assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), 0);
    let mut snapshot = f.handle.snapshot(false).unwrap();
    let owned = snapshot.directory.clone();
    snapshot.prepare_directory().unwrap(); snapshot.prepare_directory().unwrap();
    assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), 1);
    let decisions = repair::ImageDecisions::create(&owned.join("image-decisions")).unwrap();
    assert!(repair::ImageDecisions::create(&owned.join("image-decisions")).is_err());
    drop(decisions);
    // Cancellation after actual creation keeps the existing non-Stop cleanup.
    f.handle.0.cancel.store(true, Ordering::Release);
    assert!(snapshot.prepare_directory().is_err());
    drop(snapshot);
    assert!(!owned.exists());
}

#[test]
fn occurrence_reduction_error_removes_its_created_snapshot_work() {
    let f = Fixture::new(); f.read(0, 0, true);
    let file = format!("raw/images/{}.png", "a".repeat(64));
    append_png_provenance(&f, png_occurrence(1, &file, 10));
    // The reduction discovers a missing digest dependency only after creating
    // its actual work directories. Its error must not strand those directories.
    fs::write(f.handle.0.root.join("touched-png/missing.png"), b"").unwrap();
    let error = f.handle.correct_images(&mut Vec::new(), &mut ImageProgress::default(), 1).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), 1);
    assert!(fs::read_dir(f.handle.0.root.join("snapshots")).unwrap().next().is_none());
}

#[cfg(feature = "dev-log")]
#[test]
fn occurrence_diagnostics_report_actual_snapshot_directory_creation() {
    let log = crate::devlog::capture_fixture(|| {
        let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
        let f = Fixture::new(); f.read(0, 0, true);
        let file = format!("raw/images/{}.png", "a".repeat(64));
        append_png_provenance(&f, png_occurrence(1, &file, 10));
        f.handle.correct_images(&mut Vec::new(), &mut ImageProgress::default(), 1).unwrap();
        assert_eq!(f.handle.0.snapshot_directories.load(Ordering::Relaxed), 1);
    });
    assert!(log.contains("history_snapshot_directory=1/"));
}

#[cfg(feature = "dev-log")]
#[path = "tests/performance.rs"]
mod performance;
