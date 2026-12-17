//! Live owners use the real evidence journal.
use super::*;
use super::super::context::FramePolicy;
use crate::{capture::frame::{CaptureColor, FrameExtent, FrameMetadata, MonitorGeometry},
    package::revocation::{journal::Owner as Journal, raw::{Capture, Read, Source}, timeline::Bounds},
    protocol::{CaptureEpoch, ClockOrigin, FrameId, FrameSequence, GeometryEpoch, GeometryId, MonitorId, SegmentId,
        PhysicalRect, QpcFrequency, QpcTick, UncertaintyUs, WindowId, ipc::ProcessInstance}};
use super::super::{controller::{CorrectionOwner, Receipt}, context::identity::WindowProcess};
use std::num::{NonZeroU32, NonZeroU64};

type FrameCommands = super::super::pipeline::channel::Receiver<super::super::video::JournalCommand>;
struct Fixture { withdrawals: Mutex<super::super::pipeline::channel::Receiver<Withdrawal>>, frames: Mutex<(FrameCommands, Withdrawals)>, mp4_updates: Mutex<super::super::pipeline::channel::Receiver<BundleUpdate>>, installs: Mutex<super::super::pipeline::channel::Receiver<Prepared>>, root: PathBuf, journal: Option<Journal<Raw>>, handle: Handle, policy: FramePolicy, receipt: Receipt, disk_gate: Arc<Mutex<()>> }
impl Fixture {
    fn delivered(&self, id: FrameId) -> bool {
        let mut frames = self.frames.lock().unwrap();
        let (input, delivered) = &mut *frames;
        while let Ok(command) = input.try_recv() {
            if let super::super::video::JournalCommand::Withdrawal { id, captured } = command {
                delivered.insert(id, captured);
            }
        }
        delivered.contains(id)
    }
    // Standalone fixtures drive a repair-owner pass on this thread. Release the
    // fixture lock before codecs, journal I/O, or callbacks into other owners.
    fn with_epochs<T>(&self, work: impl FnOnce(&mut Epochs) -> T) -> T {
        let mut epochs = {
            let mut registry = self.handle.0.registration.lock().unwrap();
            let mut epochs = registry.fixture_epochs.clone();
            epochs.changes = registry.fixture_epochs.changes.take();
            epochs
        };
        let result = work(&mut epochs);
        if let Some(changes) = epochs.changes {
            cache::Changes::include(&mut self.handle.0.registration.lock().unwrap().fixture_epochs.changes, changes);
        }
        result
    }
    fn advance(&self, history: &mut cache::History, snapshot: &Snapshot) -> io::Result<()> {
        let changes = self.with_epochs(|epochs| history.advance(snapshot, epochs))?;
        if let Some(change) = changes {
            if let Some(png) = self.handle.0.png_updates.get() { png.send(RepairUpdate::History(change, snapshot.prefix.readable_prefix())); }
            cache::Changes::include(&mut self.handle.0.registration.lock().unwrap().fixture_epochs.changes, change);
        }
        Ok(())
    }
    fn drain_mp4(&self, progress: &mut bundles::Progress) {
        let mut withdrawals = self.withdrawals.lock().unwrap();
        while let Ok(update) = withdrawals.try_recv() { progress.receive_withdrawal(update.id, update.captured); }
        let mut input = self.mp4_updates.lock().unwrap();
        while let Ok(update) = input.try_recv() { progress.receive(update); }
    }
    fn process(&self, snapshot: &Snapshot, progress: &mut bundles::Progress) -> io::Result<WaitFor> {
        self.advance(&mut progress.fixture_history, snapshot)?;
        self.drain_mp4(progress);
        if let Some(wait) = progress.fixture_installation(&self.handle)? { return Ok(wait); }
        self.with_epochs(|epochs| bundles::process(&self.handle, snapshot, progress, epochs))
    }
    fn correct_images(&self, progress: &mut ImageProgress, rows: u64) -> io::Result<ImageCorrection> {
        // This inline driver stands in for a healthy controller and PNG owner.
        // Another role may have consumed the previous sample on this thread.
        self.handle.0.worker.fixture_repair_handoff();
        progress.fixture_connect(&self.handle);
        let bytes = if rows == 0 { 0 } else { fs::metadata(self.root.join("raw/image_provenance.jsonl"))?.len() };
        self.handle.correct_images(self.receipt.clock, progress, crate::package::journal::ReadablePrefix { rows, bytes }, |_| Ok(()))
    }
    fn new() -> Self { Self::with_start(true) }
    fn with_start(started: bool) -> Self {
        Self::with_root(started, std::env::temp_dir(), super::super::pipeline::channel::CAPACITY, SessionTimeUs(0))
    }
    #[cfg(feature = "dev-log")]
    fn performance(observed_frames: usize) -> Self {
        let parent = std::env::var_os("SCREEN_FIX_PERF_ROOT").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&parent).unwrap();
        Self::with_root(true, parent, observed_frames.max(super::super::pipeline::channel::CAPACITY), SessionTimeUs(0))
    }
    fn with_root(started: bool, parent: PathBuf, observed_frames: usize, withdrawal_time: SessionTimeUs) -> Self {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = parent.join(format!("screen-fix-live-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap(); fs::create_dir(root.join("raw")).unwrap();
        let journal = Journal::<Raw>::start(root.join("raw/evidence.jsonl"), |_| {}).unwrap();
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        let receipt = Receipt { clock, qpc: QpcTick(0), tick_anchor: None,
            boundary: AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) } };
        let worker = WorkerSession::still_fixture(root.clone());
        if started { worker.fixture_boundary(receipt, false); worker.fixture_repair_disk(); }
        let (install, installs) = super::super::pipeline::channel::channel(Default::default());
        // This fixture inspects Frames deliveries after a complete correction pass.
        let (send, frames) = super::super::pipeline::channel::channel_with_capacity(Default::default(), observed_frames);
        let handle = Handle::create(&root, &worker, journal.recorder(), install, send).unwrap();
        handle.0.fixture_withdrawal_time.set(withdrawal_time).unwrap();
        let (direct, withdrawals) = super::super::pipeline::channel::channel(Default::default());
        handle.0.mp4_withdrawals.set(direct).map_err(|_| ()).unwrap();
        let (mp4, mp4_updates) = super::super::pipeline::channel::channel(Default::default());
        handle.0.mp4_updates.set(mp4).map_err(|_| ()).unwrap();
        let policy = FramePolicy::with_evidence(worker.pipeline_notify(), Capture { observer_qpc: clock.origin_qpc, frequency: clock.qpc_frequency, recorder: journal.recorder() });
        assert!(policy.attach_live(handle.clone()));
        if started { policy.bind_origin(clock); }
        if started { handle.fixture_epoch(receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}")); }
        Self { withdrawals: Mutex::new(withdrawals), frames: Mutex::new((frames, Default::default())), mp4_updates: Mutex::new(mp4_updates), installs: Mutex::new(installs), root, journal: Some(journal), handle, policy, receipt, disk_gate: Arc::new(Mutex::new(())) }
    }
    fn read(&self, before: i64, after: i64, allowed: bool) {
        let _disk = self.disk_gate.lock().unwrap();
        let window = allowed.then_some(WindowProcess { window: WindowId(1),
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 }, thread: NonZeroU32::MIN });
        self.policy.publish_observed_for_source(window, Read { clock: self.receipt.clock, before: QpcTick(before), after: QpcTick(after) },
            self.receipt.boundary, false, self.policy.event_revision(), self.handle.0.worker.active_source(AdmissionEpoch(1)));
    }
    fn event(&self, source: i64, received: i64) {
        Capture { observer_qpc: self.receipt.clock.origin_qpc, frequency: self.receipt.clock.qpc_frequency, recorder: self.journal.as_ref().unwrap().recorder() }.append(QpcTick(received),
            Source::Transition { foreground: true, prohibited: None, source_tick: None, anchor: None, bounds: Some((QpcTick(source), QpcTick(source))) });
        self.policy.foreground_unavailable_at(Some(SessionTimeUs(source)));
    }
}
#[test]
fn foreground_exit_preserves_its_cause_in_source_evidence() {
    use screen_fix_native_observation::events::ForegroundExit;
    for exit in [ForegroundExit::Stopped, ForegroundExit::Unexpected] {
        let mut f = Fixture::new();
        f.read(0, 0, true);
        f.policy.foreground_closed(exit);
        f.journal.take().unwrap().seal().unwrap();
        let data = fs::read_to_string(f.root.join("raw/evidence.jsonl")).unwrap();
        let records: Vec<Raw> = data.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert!(matches!(records[0].source, Source::Snapshot { .. }));
        if exit == ForegroundExit::Unexpected {
            assert_eq!(records.len(), 2);
            assert!(matches!(records[1].source, Source::Barrier));
        } else {
            assert_eq!(records.len(), 1);
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.handle.0.fixture_frames.lock().unwrap().take());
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
pub(in crate::platform::windows) fn frame(sequence: u64, source: i64) -> FrameMetadata {
    FrameMetadata { capture_source: crate::package::metadata::SelectedSourceKind::Ordinary, id: FrameId { monitor: MonitorId(1), epoch: CaptureEpoch(1), sequence: FrameSequence(sequence) },
        geometry: MonitorGeometry { id: GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) },
            bounds: PhysicalRect::new(0, 0, 320, 240).unwrap(), dpi_x: None, dpi_y: None },
        admission: AdmissionEpoch(1), approval_generation: None,
        source_t_us: SessionTimeUs(source), recv_t_us: SessionTimeUs(source + 1), source_uncertainty_us: Some(UncertaintyUs(0)),
        color: CaptureColor::Sdr, extent: FrameExtent::new(320, 240).unwrap() }
}
#[test]
fn closed_withdrawals_keep_exact_source_identity() {
    let f = Fixture::new();

    let retained = frame(2, 150).id;
    f.handle.withdraw_capture(frame(1, 150).id, SessionTimeUs(150)).unwrap();
    assert!(!f.delivered(retained));
    f.handle.withdraw_capture(retained, SessionTimeUs(150)).unwrap();
    f.handle.withdraw_capture(retained, SessionTimeUs(150)).unwrap();
    assert!(f.delivered(retained));
    let closed = std::mem::take(&mut f.frames.lock().unwrap().1);
    let other = frame(3, 150).id;
    for id in [retained, retained, other, other, retained] {
        assert_eq!(closed.contains(id), id == retained);
    }
}

#[test]
fn withdrawal_age_limit_applies_before_the_first_sweep() {
    let f = Fixture::new();
    let mut png = ImageProgress::default();
    png.fixture_connect(&f.handle);
    let mut video = bundles::Progress::default();
    let boundary = SessionTimeUs(-60_000_000);
    let expired = SessionTimeUs(boundary.0 - 1);
    let old = frame(1, expired.0).id;
    let exact = frame(2, boundary.0).id;
    let recent = SessionTimeUs(boundary.0 + 1);
    let inside = frame(3, recent.0).id;
    assert!(f.handle.withdraw_capture(inside, recent).unwrap());
    assert!(f.delivered(inside));
    let after_limit = f.handle.withdraw_capture(old, expired).unwrap();
    println!("PERF_LAST phase=withdrawal_age age_us=60000001 expected=false actual={after_limit}");
    assert!(!after_limit);
    assert!(!f.delivered(old));
    let at_limit = f.handle.withdraw_capture(exact, boundary).unwrap();
    println!("PERF_LAST phase=withdrawal_age age_us=60000000 expected=true actual={at_limit}");
    assert!(at_limit);
    assert!(f.delivered(exact));

    // The sweep overtakes delivery by one microsecond. It can expire active
    // marks but cannot cancel a withdrawal already accepted at the boundary.
    png.expire(SessionTimeUs(1));
    video.expire(SessionTimeUs(boundary.0 + 1));
    png.receive_events();
    f.drain_mp4(&mut video);
    assert!(png.withdrawn(exact));
    for pending in [png.finish(), video.finish(false)] {
        assert!(pending.contains(inside));
        assert!(pending.contains(exact));
        assert!(!pending.contains(old));
    }
}

#[test]
fn timely_withdrawal_survives_empty_prefix_and_late_publication_without_rearming() {
    let f = Fixture::with_root(true, std::env::temp_dir(), super::super::pipeline::channel::CAPACITY, SessionTimeUs(1000));
    let mut progress = ImageProgress::default();
    progress.fixture_connect(&f.handle);
    let at = SessionTimeUs(50);
    let id = frame(1, at.0).id;
    assert!(f.handle.withdraw_capture(id, at).unwrap());
    assert_eq!(f.correct_images(&mut progress, 0).unwrap(), ImageCorrection::Complete);
    progress.expire(SessionTimeUs(at.0 + 60_000_001));
    assert!(progress.withdrawn(id));
    assert!(!f.handle.images_dirty(&progress));

    let file = format!("raw/images/{}.png", "e".repeat(64));
    let mut row = png_occurrence(1, &file, at.0);
    row["published"] = serde_json::json!(true);
    append_png_provenance(&f, row);
    let bytes = fs::metadata(f.root.join("raw/image_provenance.jsonl")).unwrap().len();
    let mut revoked = std::collections::HashSet::new();
    let prefix = crate::package::journal::ReadablePrefix { rows: 1, bytes };
    f.handle.correct_images(f.receipt.clock, &mut progress, prefix, |batch| {
        revoked.extend(batch.frames);
        Ok(())
    }).unwrap();
    assert_eq!(revoked, std::collections::HashSet::from([id]));
    assert!(!f.handle.images_dirty(&progress));
    progress.expire(SessionTimeUs(at.0 + 120_000_001));
    assert!(!f.handle.images_dirty(&progress));
    let transferred = progress.finish();
    assert!(transferred.contains(id));
    // Both halves can name one digest. Only the matching capture is forbidden.
    let image = |id: FrameId| serde_json::json!({"id":id, "capture_source":"ordinary",
        "approval_generation":1, "recv_t_us":51, "source_t_us":50});
    let other = frame(2, at.0).id;
    let relative = file.strip_prefix("raw/").unwrap();
    for (before, seen) in [(id, other), (other, id), (id, id)] {
        let mut row = serde_json::json!({"kind":"still", "admission_epoch":1,
            "file":relative, "frame":image(before), "seen_frame":image(seen), "seen_outcome":{"kind":"saved"}});
        super::super::repair::correct_still_row(&mut row, &mut |_, _, _| Ok(true),
            &mut |target| Ok(transferred.contains(target)), &mut |_, _| Ok(())).unwrap();
        assert_eq!(row["file"].as_str(), (before != id).then_some(relative));
        assert_eq!(row["seen_file"].as_str(), (seen != id).then_some(relative));
    }
}

#[test]
fn old_queued_source_is_checked_and_cannot_reappear_after_reopening() {
    let f = Fixture::new();
    f.read(0, 0, true); f.event(120, 250); f.read(260, 260, false); f.read(310, 310, true); f.read(311, 311, true);
    // All three WGC results arrive together after reopening. Their original
    // source times fall before, inside and after the prohibition.
    let mut good = frame(1, 100);
    let mut bad = frame(2, 150);
    let mut reopened = frame(3, 320);
    for queued in [&mut good, &mut bad, &mut reopened] {
        queued.recv_t_us = SessionTimeUs(330);
        queued.source_uncertainty_us = None;
    }
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &reopened).unwrap(), Some(true));
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &good).unwrap(), Some(true));
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &bad).unwrap(), Some(false));
    assert!(!f.delivered(bad.id), "local interval rejection needs no disk marker");
    assert!(!f.delivered(good.id));
    f.read(400, 400, true);
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &bad).unwrap(), Some(false));
    assert_eq!(super::super::video::fixture_source_permission(&f.policy, &good).unwrap(), Some(true));
}
#[test]
fn delayed_wgc_frame_in_short_reopened_interval_keeps_its_source_permission() {
    let f = Fixture::new();
    f.read(0, 0, true);
    f.event(100, 110);
    f.read(120, 120, false);
    f.read(200, 200, true);
    f.read(201, 201, true);
    f.event(210, 220);
    f.read(230, 230, false);
    f.read(300, 300, true);
    f.read(301, 301, true);

    for (sequence, source, allowed) in [(1, 150, false), (2, 205, true), (3, 250, false)] {
        let mut queued = frame(sequence, source);
        queued.source_uncertainty_us = None;
        queued.recv_t_us = SessionTimeUs(330);
        let decision = super::super::video::fixture_source_permission(&f.policy, &queued).unwrap();
        assert_eq!(decision, Some(allowed), "WGC source time {source}");
        assert!(!f.delivered(queued.id), "local interval rejection needs no disk marker");
    }
}

#[test]
fn history_keeps_raw_reads_and_marks_unknown_or_overlapping_reads() {
    let mut history = cache::History::default();
    let f = Fixture::new();
    let mut changed = || {
        let snapshot = f.handle.snapshot(false).unwrap();
        f.with_epochs(|epochs| history.advance(&snapshot, epochs)).unwrap().is_some()
    };
    f.read(0, 0, true);
    assert!(changed());
    f.read(10, 11, true); f.read(20, 21, true);
    assert!(!changed());
    f.read(30, 31, false);
    assert!(changed());
    f.read(40, 41, false);
    assert!(!changed());
    f.read(40, 42, false);
    assert!(changed(), "overlap cannot be ignored");
    let prefix = f.journal.as_ref().unwrap().snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap();
    let normalized = prefix.normalize(f.receipt.clock, &f.root.join("normalized"), || Ok(())).unwrap();
    assert_eq!(normalized.sources_checked(&f.root.join("normalized-source"), &|| Ok(())).unwrap().revision(), 6, "stable reads remain available to a delayed event");
    f.event(15, 50);
    assert!(changed());
    f.read(60, 60, true);
    assert!(changed());
}
#[test]
fn unchanged_foreground_revision_does_not_dispatch_media_correction() {
    let mut history = cache::History::default();
    let f = Fixture::new();
    let mut png = ImageProgress::default();
    png.fixture_connect(&f.handle);
    f.read(0, 0, true);
    let initial = f.handle.snapshot(false).unwrap();
    f.advance(&mut history, &initial).unwrap();
    {
        let mut state = f.handle.0.registration.lock().unwrap();
        state.fixture_epochs.changes.take();
        let _ = png.receive_updates();
    }
    let raw = Capture { observer_qpc: f.receipt.clock.origin_qpc, frequency: f.receipt.clock.qpc_frequency, recorder: f.journal.as_ref().unwrap().recorder() };
    for prohibited in [false, true] {
        raw.append(QpcTick(50), Source::Transition { foreground: true, prohibited: Some(prohibited),
            source_tick: None, anchor: None, bounds: Some((QpcTick(20), QpcTick(20))) });
        let snapshot = f.handle.snapshot(false).unwrap();
        f.advance(&mut history, &snapshot).unwrap();
        let state = f.handle.0.registration.lock().unwrap();
        assert_eq!(state.fixture_epochs.changes.is_some(), prohibited);
        assert_eq!(png.receive_updates().0.is_some(), prohibited);
    }
}

#[test]
fn split_and_repeat_correction_leave_the_next_capture_id_available() {
    use super::super::video::next_capture_segment;
    let monitor = MonitorId(1);
    let mut numbers = std::collections::BTreeMap::new();
    let first = next_capture_segment(0).unwrap();
    let split_a = bundles::next_replacement_segment(&mut numbers, monitor).unwrap();
    let split_b = bundles::next_replacement_segment(&mut numbers, monitor).unwrap();
    let rotation = next_capture_segment(first.0).unwrap();
    let corrected_again = bundles::next_replacement_segment(&mut numbers, monitor).unwrap();
    assert_eq!((first.0, rotation.0, next_capture_segment(rotation.0).unwrap().0), (1, 3, 5));
    assert_eq!((split_a.0, split_b.0, corrected_again.0), (2, 4, 6));
    assert_eq!(bundles::next_replacement_segment(&mut numbers, MonitorId(2)).unwrap().0, 2);
}

#[test]
fn segment_number_exhaustion_does_not_wrap_or_reissue_ids() {
    use super::super::video::next_capture_segment;
    assert_eq!(next_capture_segment(u32::MAX - 2), Some(SegmentId(u32::MAX)));
    assert_eq!(next_capture_segment(u32::MAX), None);
    let monitor = MonitorId(1);
    let mut numbers = std::collections::BTreeMap::from([(monitor, u32::MAX - 3)]);
    assert_eq!(bundles::next_replacement_segment(&mut numbers, monitor).unwrap().0, u32::MAX - 1);
    assert!(bundles::next_replacement_segment(&mut numbers, monitor).is_err());
    assert_eq!(numbers[&monitor], u32::MAX - 1);
}

// Video fixtures without a merge still provide an actually flushed canonical
// journal. Registration and capture policy can be exercised on separate threads.
impl Handle {
    pub(in crate::platform::windows) fn register_video(&self, summary: &crate::package::metadata::SegmentSummary,
        rows: &[super::super::slots::Row], grace: i64) -> Result<(), super::super::ProbeError> {
        use crate::package::{ArtifactKind, journal::JournalFile};
        // Measure the actual released-file handoff, including verified rows.
        #[cfg(feature = "dev-log")]
        let _registration = super::super::video_diagnostics::owner_span(
            super::super::video_diagnostics::Stage::VideoRegister,
            [u64::from(summary.monitor.0), u64::from(summary.segment.0), rows.len() as u64]);
        let mut slot = self.0.fixture_frames.lock().unwrap();
        if slot.is_none() {
            let path = self.root().join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
            *slot = Some(JournalFile::create(StreamId::Frames, path)?);
        }
        let file = slot.as_mut().unwrap();
        self.record_segment(summary.clone()).map_err(|error| self.failure(error))?;
        for row in rows {
            let mut value = serde_json::to_value(row).unwrap();
            value["decision_grace_us"] = grace.unsigned_abs().into();
            file.append_verified(row.receipt, &mut value)?;
        }
        self.register_written_video([(summary, rows)], file.rewrite_version(), file.readable_prefix()?)
    }
}

/// Invoked by the existing isolated native codec qualification at both rates.
/// Each correction uses the actual CURRENT version, never the original MP4.
pub(in crate::platform::windows) fn native_transactions(original: &Path, fps: u32,
    verify: impl Fn(&Path, &[(usize, i64)])) {
    for pending in [false, true] {
        native_transaction(original, fps, pending, &verify);
    }
}

fn native_transaction(original: &Path, fps: u32, pending: bool, verify: &impl Fn(&Path, &[(usize, i64)])) {
    use crate::{package::{ArtifactKind, metadata::{SegmentSummary, SegmentEncoding, VideoCapacity, Geometry},
        revocation::rows::Rows}, protocol::SegmentId};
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
    let mut summary = summary;
    if pending { summary.published_bytes = None; }
    let input = repair::segment_input(&f.root, &summary);
    fs::create_dir_all(media.parent().unwrap()).unwrap();
    fs::copy(original, &input).unwrap();
    let frames_path = f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
    let mut writer = crate::package::journal::JournalFile::create(StreamId::Frames, frames_path.clone()).unwrap();
    for row in &index {
        let mut value = serde_json::to_value(row).unwrap();
        writer.append_verified(row.receipt, &mut value).unwrap();
    }
    writer.flush(crate::package::journal::Flush::Os).unwrap();
    f.handle.record_segment(summary.clone()).unwrap();
    f.handle.register_written_video([(&summary, index.as_slice())], writer.rewrite_version(), writer.readable_prefix().unwrap()).unwrap_or_else(|error| panic!("{error}"));
    assert!(input.is_file());
    assert_eq!(media.is_file(), !pending);
    let mut video = vec![super::super::video::empty_summary(summary.monitor, fps, true)];
    video[0].segments.push(summary.clone());
    video[0].slots = index.len() as u64;
    let mut last_version = 0;
    let mut late_tail = None;
    for forbidden in [3_usize, 5] {
        f.handle.0.worker.fixture_repair_disk();
        // The rejected interval lies strictly inside one display sample.
        let begin = base + time(forbidden)/10 + 2_000;
        let reopen = base + time(forbidden+1)/10 - 2_000;
        f.event(begin, base + time(8)/10 + forbidden as i64);
        f.read(begin+1, begin+1, false);
        f.read(reopen, reopen, true); f.read(reopen+1, reopen+1, true);
        let snapshot = f.handle.snapshot(false).unwrap();
        assert!(!f.process(&snapshot, &mut bundle_progress).unwrap().pending());
        // A ready-to-install replacement has no proof wait. It must still
        // enter the budgeted result wait without another external wake.
        assert!(f.with_epochs(|epochs| bundle_progress.needs_service(epochs)));
        assert!(bundle_progress.installation_pending(&f.handle).unwrap());
        let prepared = f.installs.lock().unwrap().try_recv().unwrap();
        if late_tail.is_none() {
            // The serial writer accepts this unrelated slot while the native
            // result still owns only its original confirmed prefix.
            let mut row = serde_json::to_value(index.last().unwrap()).unwrap();
            repair::withdraw_frame(&mut row).unwrap();
            row["slot"] = serde_json::json!(8);
            let receipt = SessionTimeUs(index.last().unwrap().receipt.0 + 1);
            writer.append_verified(receipt, &mut row).unwrap();
            row["seq"] = serde_json::json!(9);
            late_tail = Some(row);
            video[0].slots += 1;
        }
        let before = video[0].segments.clone();
        let physical = |segment| f.root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment }.relative_uri());
        assert!(before.iter().all(|segment| repair::segment_input(&f.root, segment).is_file()));
        writer = prepared.apply(writer, &mut video).unwrap().0;
        let ids: Vec<_> = video[0].segments.iter().map(|segment| segment.segment.0).collect();
        assert_eq!(ids, if forbidden == 3 { vec![2, 4] } else { vec![2, 3, 6, 8] });
        if forbidden == 3 {
            assert!(!input.exists());
            let mut rotation = summary.clone();
            rotation.published_bytes = Some(fs::metadata(original).unwrap().len());
            rotation.segment = SegmentId(3);
            rotation.common_start_us = SessionTimeUs(base + time(9) / 10);
            rotation.encoding.as_mut().unwrap().first_frame = frame(10, rotation.common_start_us.0).id;
            let mut rows = Vec::new();
            for i in 0..8 {
                let start = base + time(9+i)/10;
                let metadata = frame((10+i) as u64, start);
                let slot = Slot { index: (9+i) as u64, start: SessionTimeUs(start), end: SessionTimeUs(base + time(10+i)/10) };
                let mut row = Row::pending(MonitorId(1), AdmissionEpoch(1), slot, slot.end, slot.end,
                    Some(FrameSource { metadata: &metadata, change: Some(1.0), repeated: false }), Some(false));
                row.decision_grace_us = Some(0);
                row.verified(rotation.segment, i as u64, time(i), time(i+1)-time(i));
                rows.push(row);
            }
            writer = super::super::video::publish_fixture_rotation(writer, &mut video, &f.root, &f.handle, original, rotation, rows, pending);
            assert_eq!(video[0].segments.iter().map(|item| item.segment.0).collect::<Vec<_>>(), [2, 3, 4]);
            f.drain_mp4(&mut bundle_progress);
            let (before, mut published) = f.handle.fixture_segment_rows(&bundle_progress, MonitorId(1), SegmentId(3)).unwrap();
            assert_eq!(before, 9);
            for local in 0..8 {
                let row = published.next(&|| Ok(())).unwrap().unwrap();
                assert_eq!(row["segment"], 3);
                assert_eq!(row["frame_in_segment"], local);
                assert_eq!(row["slot"], 9 + local);
            }
            assert!(published.next(&|| Ok(())).unwrap().is_none());
        }
        for segment in &before {
            assert_eq!(physical(segment.segment).is_file(), video[0].segments.iter().any(|item| item.segment == segment.segment));
        }
        let version = writer.rewrite_version();
        assert!(version > last_version);
        assert!(!f.handle.0.root.join("video-stage").exists(), "verified job files were released");
        last_version = version;
        let current_root = &f.root;
        let current_video = &video[0];
        let mut rows = Rows::open(&current_root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap();
        let mut retained = std::collections::BTreeMap::<SegmentId,Vec<(usize,i64)>>::new();
        let mut originals = Vec::new();
        while let Some(row) = rows.next(&|| Ok(())).unwrap() {
            if row["encoded"] == false { continue; }
            let id: FrameId = serde_json::from_value(row["frame_id"].clone()).unwrap();
            let source = id.sequence.0 as usize - 1;
            if row["segment"] == 3 {
                let local = row["frame_in_segment"].as_u64().unwrap() as usize;
                assert_eq!(source, 9 + local);
                assert_eq!(row["slot"], source as u64);
                retained.entry(SegmentId(3)).or_default().push((local, row["pts_100ns"].as_i64().unwrap()));
                continue;
            }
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
        assert!(!f.process(&snapshot, &mut bundle_progress).unwrap().pending());
        assert!(f.installs.lock().unwrap().try_recv().is_err());
        // A stable foreground read must not reopen the unchanged media or its journal.
        f.read(reopen+2,reopen+2,true);
        let same=f.handle.snapshot(false).unwrap();
        let provenance=current_root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
        let hidden=provenance.with_extension("fixture-hidden"); fs::rename(&provenance,&hidden).unwrap();
        let mut hidden_media=Vec::new();
        for segment in &current_video.segments {
            let path=current_root.join(ArtifactKind::VideoSegment { monitor:current_video.monitor,segment:segment.segment }.relative_uri());
            let hidden=path.with_extension("fixture-hidden");fs::rename(&path,&hidden).unwrap();hidden_media.push((path,hidden));
        }
        assert!(!f.process(&same, &mut bundle_progress).unwrap().pending());
        fs::rename(hidden,provenance).unwrap();for (path,hidden) in hidden_media { fs::rename(hidden,path).unwrap(); }
    }
    // The logical source group survived two rewrites. A withdrawal against
    // one retained picture must select it through its current physical mapping.
    f.handle.withdraw_capture(frame(7, base + time(6)/10).id, SessionTimeUs(base + time(6)/10)).unwrap();
    let snapshot = f.handle.snapshot(false).unwrap();
    assert!(!f.process(&snapshot, &mut bundle_progress).unwrap().pending());
    assert!(f.installs.lock().unwrap().try_recv().is_ok(), "physical segment containing the withdrawn source was selected");
    let final_stream = writer.finish().unwrap();
    assert_eq!(final_stream.rows, 17);
    assert_eq!(final_stream.last_receipt, Some(SessionTimeUs(base + time(17)/10)));
    assert_eq!(video[0].encoded, 14);
    let mut rows = Rows::open(&frames_path).unwrap();
    let mut seen = 0;
    while let Some(row) = rows.next(&|| Ok(())).unwrap() {
        seen += 1; assert_eq!(row["seq"], seen);
        if seen == 9 { assert_eq!(Some(&row), late_tail.as_ref()); }
        if row["encoded"] == false { continue; }
        let segment: SegmentId = serde_json::from_value(row["segment"].clone()).unwrap();
        assert!(video[0].segments.iter().any(|entry| entry.segment == segment));
        assert!(f.root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment }.relative_uri()).is_file());
    }
    assert_eq!(seen, 17);
}

#[test]
fn png_live_withdrawal_preserves_files_and_never_resurrects_withdrawn_occurrences() {
    use crate::package::revocation::rows::Writer;
    let f = Fixture::new();
    f.read(0,0,true); f.event(120,250); f.read(260,260,false); f.read(310,310,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let shared = format!("raw/images/{}.png", "a".repeat(64));
    let revoked = format!("raw/images/{}.png", "b".repeat(64));
    for path in [&shared,&revoked] { fs::write(f.root.join(path), b"fixture image bytes").unwrap(); }
    let mut writer = Writer::create(&f.root.join("raw/image_provenance.jsonl")).unwrap();
    for (id,source,file) in [(1,100,&shared),(2,150,&shared),(3,150,&revoked)] {
        writer.row(&serde_json::json!({"seq":id,"file":file,"capture_source":"ordinary","frame_id":frame(id,source).id,
            "admission_epoch":1,"source_t_us":source,"source_uncertainty_us":0,"approval_generation":1,"published":true})).unwrap();
    }
    writer.finish(&|| Ok(())).unwrap();
    let mut progress = ImageProgress::default();
    assert_eq!(f.correct_images(&mut progress, 3).unwrap(), ImageCorrection::Complete);
    assert!(f.root.join(&shared).is_file()); assert!(f.root.join(&revoked).exists());
    assert!(!f.delivered(frame(1,100).id));
    assert!(f.delivered(frame(2,150).id));
    assert!(f.delivered(frame(3,150).id));
    f.read(400,400,true);
    assert_eq!(f.correct_images(&mut progress, 3).unwrap(), ImageCorrection::Complete);
    assert!(f.root.join(&shared).exists()); assert!(f.root.join(&revoked).exists());
}

#[test]
fn still_completion_after_correction_cannot_restore_a_withdrawn_reference() {
    use crate::package::{ArtifactKind, journal::JournalOwner};
    use super::super::{still_rows::StillJournal, stills::saved_row};

    let f = Fixture::with_root(true, std::env::temp_dir(), super::super::pipeline::channel::CAPACITY, SessionTimeUs(1000));
    let path = f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri());
    let (mut ingress, writer) = JournalOwner::spawn(StreamId::Stills, path.clone(),
        |error| {
            eprintln!("Stills fixture failed at {:?}: {:?}", error.step, error.source);
        }).unwrap();
    let (lanes, mut stills) = StillJournal::new(1, Default::default());
    let mut progress = ImageProgress::default();
    progress.fixture_connect(&f.handle);
    let at = SessionTimeUs(1000);
    let pending = lanes[0].reserve(at).unwrap();
    stills.receive_inputs();
    let saved = saved_row();
    let value = saved.value().unwrap();
    let id = serde_json::from_value(value["frame"]["id"].clone()).unwrap();
    let captured = SessionTimeUs(value["frame"]["source_t_us"].as_i64().unwrap());
    assert!(f.handle.withdraw_capture(id, captured).unwrap());
    let targets = std::collections::BTreeSet::from([format!("raw/{}", value["file"].as_str().unwrap())]);
    let live = f.handle.clone();
    ingress.correct_stills(move |writer| live.correct_current_stills(writer, &RevokedImages { files: targets, frames: [id].into() })).unwrap();

    progress.receive_events();
    progress.expire(SessionTimeUs(captured.0 + 60_000_001));
    pending.finish(saved);
    drop(lanes);
    stills.finish(&mut ingress, Some(&mut progress)).unwrap_or_else(|error| panic!("{error}"));
    drop(ingress);
    assert_eq!(writer.finish().unwrap().data_rows, 1);
    let row: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(row["recv_t_us"], at.0);
    assert_eq!(row["kind"], "still_dropped");
    assert_eq!(row["outcome"]["reason"], "approval_revoked");
    assert!(row["file"].is_null() && row["frame"].is_null());
}

#[test]
fn actual_owner_closes_registration_and_releases_job_loop() {
    use crate::package::{ArtifactKind, journal::JournalFile};
    let f = Fixture::new();
    let root = f.root.join("thread-owner"); fs::create_dir(&root).unwrap(); fs::create_dir(root.join("raw")).unwrap();
    let policy = FramePolicy::default();
    let mut owner = Owner::start(&root, &f.handle.0.worker, f.journal.as_ref().unwrap().recorder(), super::super::pipeline::channel::channel(Default::default()).0, super::super::pipeline::channel::channel(Default::default()).0).unwrap();
    let handle = owner.handle(); assert!(policy.attach_live(handle.clone()));
    let wake = Arc::new(super::super::pipeline::Wake::default());
    wake.bind();
    let (png, mut updates) = super::super::pipeline::channel::channel(wake);
    assert!(handle.0.png_updates.set(png).is_ok());
    let boundary = f.receipt.boundary;
    let cutoff = SessionTimeUs(25);
    owner.epochs.send(Epoch { epoch: boundary.epoch, start: boundary.time, source: SelectedSourceKind::Ordinary, end: Some(cutoff) });
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(RepairUpdate::Epoch(entry)) = updates.try_recv() {
            assert_eq!(owner.handle.attempt_origin(), Some(f.receipt.clock));
            assert_eq!(entry.value.epoch, boundary.epoch);
            assert_eq!(entry.value.start, boundary.time);
            assert_eq!(entry.value.end, Some(cutoff));
            break;
        }
        assert!(Instant::now() < deadline, "the zero-frame close must reach PNG");
        updates.wait(Some(deadline));
    }
    let frames = JournalFile::create(StreamId::Frames, root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap();
    f.handle.0.worker.fixture_repair_ready(); f.handle.0.worker.begin_repair().unwrap();
    frames.finish().unwrap();
    owner.finish(&mut []).unwrap();
    assert!(owner.history.is_none() && owner.closed_jobs.is_none());
    // finish_live consumed the result. The sender lives through the closed-segment loop.
    assert!(matches!(owner.live_result.recv_timeout(Duration::from_secs(8)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)),
        "repair owner must release the result sender after the last job");
    assert!(handle.0.registration.lock().unwrap().closed);
    assert!(!root.join("live_repair").exists());
    assert!(!f.handle.0.worker.attempt_failed(), "successful finish precedes the deliberately invalid transfer");
    assert!(handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(1))).is_err());
    assert!(f.handle.0.worker.attempt_failed(), "a rejected post-close transfer reports its existing fault");
}

#[test]
fn png_owner_waits_for_admission_then_corrects_and_can_cancel_before_start() {
    use crate::package::{ArtifactKind, metadata::AttemptLayout};
    use super::super::{pipeline::Dispatcher, still_png};
    use std::sync::mpsc::sync_channel;

    for cancel in [false, true] {
        let f = Fixture::with_start(false);
        let dispatcher = Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
        f.handle.0.worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
        let layout = AttemptLayout::still_fixture(f.root.clone());
        let (png, lanes, mut worker) = still_png::Worker::new(1);
        let (journal, journal_owner) = worker.fixture_journal(f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri()));
        worker.connect_boundaries(&f.handle.0.worker.pipeline_notify()).unwrap_or_else(|e| panic!("{e}"));
        worker.attach_live(&f.policy).unwrap_or_else(|e| panic!("{e}"));
        let (entered, iterations) = sync_channel(0);
        let (resume, next) = sync_channel(0);
        worker.fixture_iteration(entered, next);
        let file = format!("raw/images/{}.png", "d".repeat(64));
        let record = serde_json::json!({
                    "seq":1,"file":file,"capture_source":"ordinary","frame_id":frame(1,150).id,
                    "admission_epoch":1,"source_t_us":150,"source_uncertainty_us":0,
                    "approval_generation":1,"published":true
                }).to_string()+"\n";
        worker.fixture_provenance_prefix(1, record.len() as u64);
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
                fs::write(f.root.join(&file), b"forbidden fixture image").unwrap();
                session.fixture_boundary(f.receipt, false);
                f.policy.bind_origin(f.receipt.clock);
                session.fixture_repair_disk();
                f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}"));
                f.read(0, 0, true); f.event(120, 250); f.read(260, 260, false);
                fs::write(f.root.join("raw/image_provenance.jsonl"), &record).unwrap();
                assert!(session.started());
            }
            resume.send(()).unwrap();
            iterations.recv_timeout(Duration::from_secs(8)).expect("PNG must service the control transition");
            if cancel {
                assert!(!session.started());
                assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), 0);
            } else {
                assert!(f.root.join(format!("raw/images/{}.png", "d".repeat(64))).exists());
                assert!(f.delivered(frame(1,150).id));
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
fn proof_fences_preserve_strict_capture_and_closed_epoch_boundaries() {
    let t = SessionTimeUs;
    assert!(WaitFor::capture(t(100), t(100), None).unwrap().pending());
    assert!(!WaitFor::capture(t(100), t(101), None).unwrap().pending());
    assert!(!WaitFor::time(t(100), t(100), None).pending());
    assert_eq!(WaitFor::capture(t(100), t(90), Some(t(95))).unwrap().fence, Some(t(95)));
    assert!(!WaitFor::capture(t(i64::MAX), t(95), Some(t(95))).unwrap().pending());
    assert!(WaitFor::capture(t(i64::MAX), t(95), None).is_err());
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
fn queued_png_applies_delivered_ban_without_waiting_for_history() {
    use super::super::{readback::fixture_pixels, still_png::{Worker, Priority, Outcome, Dropped}};
    use crate::package::metadata::{AttemptLayout, PngCounters};
    for prohibited in [false, true] {
        let f = Fixture::new();
        let layout = AttemptLayout::still_fixture(f.root.clone());
        fs::create_dir(f.root.join("raw/images")).unwrap();
        let (inbox, _rows, mut worker) = Worker::new(1);
        worker.attach_live(&f.policy).unwrap_or_else(|e| panic!("{e}"));
        let mut pixels = fixture_pixels(1);
        pixels.metadata.source_t_us = SessionTimeUs(150);
        pixels.metadata.recv_t_us = SessionTimeUs(151);
        let id = pixels.metadata.id;
        let ticket = inbox.request(pixels, Priority::BeforeSeen, true).unwrap();
        if prohibited { f.policy.foreground_unavailable_at(Some(SessionTimeUs(150))); }
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        let mut counters = PngCounters::default();
        f.policy.fixture_with_write(|| {
            worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
        });
        let outcome = ticket.poll();
        if prohibited {
            assert!(matches!(outcome, Some(Outcome::Dropped(Dropped::ApprovalSuppressed))));
        } else {
            assert!(matches!(outcome, Some(Outcome::Saved { reused: false, .. })));
        }
        assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), snapshots);
        assert!(!f.delivered(id));
        assert!(!f.handle.0.worker.attempt_failed());
    }
}

#[test]
fn png_owner_waits_for_missing_epoch_without_rebuilding_on_healthy_disk_updates() {
    use crate::package::{ArtifactKind, metadata::AttemptLayout};
    use super::super::{pipeline::Dispatcher, still_png};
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
    let (png, lanes, mut worker) = still_png::Worker::new(1);
    let (journal, journal_owner) = worker.fixture_journal(f.root.join(ArtifactKind::Journal(StreamId::Stills).relative_uri()));
    worker.attach_live(&f.policy).unwrap_or_else(|e| panic!("{e}"));
    let (entered, iterations) = sync_channel(0);
    let (resume, next) = sync_channel(0);
    worker.fixture_iteration(entered, next);
    worker.fixture_provenance_prefix(1, fs::metadata(f.root.join("raw/image_provenance.jsonl")).unwrap().len());
    thread::scope(|scope| {
        let (png, lanes, resume, iterations) = (png, lanes, resume, iterations);
        let session = &f.handle.0.worker;
        let task = scope.spawn(move || worker.run(&layout, journal, session));
        iterations.recv_timeout(Duration::from_secs(8)).unwrap();
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        assert_eq!(snapshots, 2);
        assert!(f.root.join(&file).exists());
        for _ in 0..2 {
            session.fixture_repair_disk();
            resume.send(()).unwrap();
            iterations.recv_timeout(Duration::from_secs(8)).unwrap();
            assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), snapshots,
                "Healthy disk notifications cannot rerun an unchanged pending proof");
        }
        // Epoch publication alone, without a new PNG or policy event, must
        // release correction. The image lies outside this closed domain.
        f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap_or_else(|error| panic!("{error}"));
        f.handle.fixture_epoch(AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100), ..f.receipt.boundary },
            SelectedSourceKind::Ordinary, Some(SessionTimeUs(140))).unwrap_or_else(|error| panic!("{error}"));
        resume.send(()).unwrap();
        iterations.recv_timeout(Duration::from_secs(8)).unwrap();
        assert!(f.root.join(&file).exists());
        assert!(f.delivered(frame(1,150).id));
        assert!(f.handle.0.snapshot_number.load(Ordering::Acquire) > snapshots);
        drop(png); drop(lanes); drop(resume); drop(iterations);
        let (_, _, result) = task.join().unwrap();
        result.unwrap_or_else(|error| panic!("{error}"));
    });
    journal_owner.finish().unwrap();
    assert!(!f.handle.0.worker.attempt_failed());
}

#[test]
fn png_saves_before_epoch_registration_without_waiting_for_history() {
    use super::super::{readback::fixture_pixels, still_png::{Worker, Priority, Outcome}};
    use crate::package::metadata::{AttemptLayout, PngCounters};
    for stop in [false, true] {
        let f = Fixture::with_start(false);
        f.handle.0.worker.fixture_boundary(f.receipt, false);
        f.policy.bind_origin(f.receipt.clock);
        f.handle.0.worker.fixture_repair_disk();
        fs::create_dir(f.root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(f.root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        worker.attach_live(&f.policy).unwrap_or_else(|e| panic!("{e}"));
        let mut pixels = fixture_pixels(1);
        pixels.metadata.source_t_us = SessionTimeUs(150);
        pixels.metadata.recv_t_us = SessionTimeUs(151);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        f.read(0, 0, true); // one read cannot establish the settled tail
        let ticket = inbox.request(pixels, Priority::BeforeSeen, true).unwrap();
        let mut counters = PngCounters::default();
        let snapshots = f.handle.0.snapshot_number.load(Ordering::Acquire);
        let revision = f.policy.event_revision();
        if stop { f.handle.0.worker.request_stop(); }
        worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
        let Some(Outcome::Saved { reference, reused: false, .. }) = ticket.poll() else {
            panic!("queued PNG must finish without waiting for epoch registration, stop={stop}");
        };
        assert_eq!(f.handle.fixture_registration_revision(), 0);
        let evidence = fs::read(f.root.join("raw/image_provenance.jsonl")).unwrap();
        let row: serde_json::Value = serde_json::from_slice(&evidence).unwrap();
        assert_eq!(row["frame_id"], serde_json::to_value(frame(1, 150).id).unwrap());
        assert_eq!(row["source_t_us"], 150);
        f.read(1, 1, true);
        assert_eq!(f.policy.event_revision(), revision, "stable reads do not invalidate old media");
        assert!(layout.path(reference.kind).exists());
        assert_eq!(f.handle.0.snapshot_number.load(Ordering::Acquire), snapshots, "no new long proof");
        assert_eq!(counters.new_images, 1);
        assert!(!f.handle.0.worker.attempt_failed());
    }
}

#[test]
fn concurrent_epoch_close_and_repeat_preserve_one_complete_update() {
    let f = Fixture::new();
    let opening = f.receipt.boundary;
    let before = f.handle.fixture_registration_revision();
    thread::scope(|scope| {
        let handle = &f.handle;
        let close = scope.spawn(move || {
            handle.0.worker.bind_correction_input(CorrectionOwner::History);
            handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100)))
        });
        let repeat = f.handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, None);
        repeat.unwrap_or_else(|e| panic!("{e}"));
        close.join().unwrap().unwrap_or_else(|e| panic!("{e}"));
    });
    let state = f.handle.0.registration.lock().unwrap();
    let entry = state.fixture_epochs.entries.get(&opening.epoch).unwrap();
    assert_eq!(entry.opened, before);
    assert_eq!(entry.updated, before + 1);
    assert_eq!(entry.value.end, Some(SessionTimeUs(100)));
    assert_eq!(state.fixture_epochs.revision, entry.updated);
}

#[test]
fn invalid_epoch_keeps_last_generation_and_reports_failure() {
    let f = Fixture::new();
    let before = f.handle.fixture_registration_revision();
    assert!(f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Elevated, None).is_err());
    assert_eq!(f.handle.fixture_registration_revision(), before);
    assert!(f.handle.fixture_registration_state().is_err());
    assert!(f.handle.0.worker.attempt_failed());
}

#[test]
fn exhausted_or_cancelled_epoch_cannot_publish() {
    for cancel in [false, true] {
        let f = Fixture::new();
        let generation = if cancel { 1 } else { u64::MAX };
        f.handle.0.registration.lock().unwrap().fixture_epochs.revision = generation;
        if cancel {
            let _ = f.handle.failure(invalid());
            assert!(f.handle.0.worker.attempt_failed());
        }
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
        assert!(f.handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, None).is_err());
        let registry = f.handle.0.registration.lock().unwrap();
        assert_eq!(registry.fixture_epochs.revision, generation);
        assert!(!registry.fixture_epochs.entries.contains_key(&opening.epoch));
    }
}

pub(in crate::platform::windows) fn handoff_summary(metadata: &FrameMetadata, segment: SegmentId) -> crate::package::metadata::SegmentSummary {
    use crate::package::metadata::{SegmentSummary, SegmentEncoding, VideoCapacity, Geometry};
    let monitor = metadata.id.monitor;
    SegmentSummary { monitor: monitor, segment, frame_count: 1,
        common_start_us: SessionTimeUs(100), local_end_100ns: 1_000, published_bytes: Some(8),
        encoding: Some(SegmentEncoding { admission_epoch: AdmissionEpoch(1), first_frame: metadata.id,
            first_geometry: GeometryEpoch(1), fps: 10, software: true, configured_peak_bitrate: 1_000_000,
            configured_mean_bitrate: 1_000_000, capacity: VideoCapacity { segment_pictures: 1, staged_slots: 2 },
            slot_decision_grace_us: 0, rejected_encoders: Vec::new() }),
        geometry: Geometry { display_id: "handoff-fixture".into(), desktop_rect: [0,0,320,240], source_size: [320,240],
            video_size: [320,240], content_rect: None, video_scale: None } }
}

fn handoff_fixture(f: &Fixture, monitor: MonitorId, segment: SegmentId) -> (crate::package::metadata::SegmentSummary, super::super::slots::Row, PathBuf) {
    use crate::package::ArtifactKind;
    use super::super::slots::{Source as FrameSource, Row, Slot};
    let mut metadata = frame(1, 100);
    metadata.id.monitor = monitor; metadata.geometry.id.monitor = monitor;
    let slot = Slot { index: 0, start: SessionTimeUs(100), end: SessionTimeUs(200) };
    let mut row = Row::pending(monitor, AdmissionEpoch(1), slot, slot.end, slot.end,
        Some(FrameSource { metadata: &metadata, change: Some(1.0), repeated: false }), Some(false));
    row.verified(segment, 0, 0, 1_000);
    let summary = handoff_summary(&metadata, segment);
    // This fixture tests the verifier-to-registration boundary, not the codec;
    // existing real-codec fixtures establish the verifier's released-file input.
    let media = f.root.join(ArtifactKind::VideoSegment { monitor: monitor, segment }.relative_uri());
    fs::create_dir_all(media.parent().unwrap()).unwrap(); fs::write(&media, b"released").unwrap();
    (summary, row, media)
}

#[test]
fn published_frame_prefix_preserves_monitor_and_media_identity() {
    let f = Fixture::new();
    let mut progress = bundles::Progress::default();
    for monitor in [MonitorId(0), MonitorId(1)] {
        let (summary, row, media) = handoff_fixture(&f, monitor, SegmentId(1));
        let id = row.frame_id.unwrap();
        let before = f.handle.fixture_registration_state().unwrap();
        f.handle.register_video(&summary, &[row], 0).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(f.handle.fixture_registration_state().unwrap(), before);
        assert_eq!(f.handle.0.registration.lock().unwrap().fixture_epochs.entries.len(), 1);
        assert!(media.is_file());
        f.drain_mp4(&mut progress);
        let (_,mut rows) = f.handle.fixture_segment_rows(&progress, monitor, summary.segment).unwrap();
        let row = rows.next(&|| Ok(())).unwrap().unwrap();
        assert_eq!(row["frame_id"], serde_json::to_value(id).unwrap());
        assert_eq!(row["monitor"], serde_json::to_value(monitor).unwrap());
        assert!(rows.next(&|| Ok(())).unwrap().is_none());
    }
    for obsolete in ["bundles","work-video","pending-video","dirty-video"] {
        assert!(!f.handle.0.root.join(obsolete).exists());
    }
    assert!(!f.handle.0.worker.attempt_failed());
}

#[test]
fn surviving_prefix_skips_evicted_publication_and_reads_next_segment() {
    use crate::package::{ArtifactKind, journal::JournalFile};
    use super::super::pipeline::channel;
    let f = Fixture::new();
    let (send, mut input) = channel::channel_with_capacity(Default::default(), 2);
    let path = f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
    let mut file = JournalFile::create(StreamId::Frames, path).unwrap();
    for number in [1, 2] {
        let (summary, row, _) = handoff_fixture(&f, MonitorId(1), SegmentId(number));
        let mut value = serde_json::to_value(&row).unwrap();
        file.append_verified(row.receipt, &mut value).unwrap();
        send.send(BundleUpdate::Published(summary));
    }
    let prefix = file.readable_prefix().unwrap();
    send.send(BundleUpdate::Prefix { version: 0, prefix });
    assert_eq!(input.depth(), 2);
    #[cfg(feature = "dev-log")]
    assert_eq!(input.counts().evicted, 1);
    let mut progress = bundles::Progress::default();
    while let Ok(update) = input.try_recv() { progress.receive(update); }
    // The Frames writer retains both rows. Only the second publication
    // survived in the correction subscriber.
    let (first, _) = f.handle.fixture_segment_rows(&progress, MonitorId(1), SegmentId(2)).unwrap();
    assert_eq!(first, 1);
    assert_eq!(file.summary().rows, 2);
}

#[test]
fn withdrawal_survives_missing_inventory_until_sealed_repair() {
    use crate::package::{ArtifactKind, journal::JournalFile};
    let f = Fixture::new();
    let path = f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
    let mut file = JournalFile::create(StreamId::Frames, path).unwrap();
    let id = frame(1, 100).id;
    for segment in [SegmentId(1), SegmentId(2)] {
        let (_, row, _) = handoff_fixture(&f, id.monitor, segment);
        assert_eq!(row.frame_id, Some(id));
        file.append_verified(row.receipt, &mut serde_json::to_value(&row).unwrap()).unwrap();
    }
    let prefix = file.readable_prefix().unwrap();
    f.handle.0.registration.lock().unwrap().frames = Some(prefix);
    let mut progress = bundles::Progress::default();
    progress.receive(BundleUpdate::Prefix { version: 0, prefix });
    progress.receive_withdrawal(id, SessionTimeUs(100));
    progress.expire(SessionTimeUs(101));
    let snapshot = f.handle.snapshot(false).unwrap();
    bundles::process(&f.handle, &snapshot, &mut progress, &mut Epochs::default()).unwrap();
    assert!(progress.finish(false).contains(id));
}

#[test]
fn full_frames_scan_rejects_a_segment_without_its_first_picture() {
    use crate::package::{ArtifactKind, journal::JournalFile};
    let f = Fixture::new();
    let (summary, mut row, _) = handoff_fixture(&f, MonitorId(1), SegmentId(1));
    row.frame_in_segment = Some(1);
    let path = f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
    let mut file = JournalFile::create(StreamId::Frames, path).unwrap();
    let mut value = serde_json::to_value(&row).unwrap();
    file.append_verified(row.receipt, &mut value).unwrap();
    let prefix = file.readable_prefix().unwrap();
    let mut scan = bundles::Scan::default();
    let inventory = [((summary.monitor, summary.segment), summary)].into_iter().collect();
    assert!(scan.next(&f.handle.snapshot(false).unwrap(), &inventory, 0, prefix, prefix.rows, |_| false, &mut None).is_err());
}

#[test]
fn incomplete_group_cannot_start_correction_before_its_last_written_mapping() {
    use crate::package::{ArtifactKind, journal::JournalFile};
    let f = Fixture::new();
    let (mut summary, mut row, media) = handoff_fixture(&f, MonitorId(1), SegmentId(1));
    summary.frame_count = 2;
    summary.encoding.as_mut().unwrap().capacity.segment_pictures = 2;
    f.handle.record_segment(summary.clone()).unwrap();
    let path = f.root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri());
    let mut file = JournalFile::create(StreamId::Frames, path).unwrap();
    let mut value = serde_json::to_value(&row).unwrap();
    file.append_verified(row.receipt, &mut value).unwrap();
    let first = file.readable_prefix().unwrap();
    // Another lane may flush this first picture before the packet is finished.
    f.handle.0.registration.lock().unwrap().frames = Some(first);
    let mut scan = bundles::Scan::default();
    let inventory = [((summary.monitor, summary.segment), summary)].into_iter().collect();
    assert!(scan.next(&f.handle.snapshot(false).unwrap(),&inventory,0,first,first.rows,|_| false, &mut None).unwrap().is_none());
    assert!(f.installs.lock().unwrap().try_recv().is_err());
    let first_id = row.frame_id.unwrap();
    f.handle.withdraw_capture(first_id, SessionTimeUs(150)).unwrap();
    row.frame_in_segment = Some(1);
    let mut value = serde_json::to_value(row).unwrap();
    file.append_verified(SessionTimeUs(201), &mut value).unwrap();
    let both = file.readable_prefix().unwrap();
    assert!(scan.next(&f.handle.snapshot(false).unwrap(),&inventory,0,both,both.rows,|_| false, &mut None).unwrap().is_some());
    assert!(media.is_file());
    assert!(f.delivered(first_id));
}

#[test]
fn live_failure_preserves_first_nested_io_cause() {
    struct Denied;
    impl std::io::Read for Denied {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Err(io::Error::from_raw_os_error(5)) }
    }
    let f = Fixture::new();
    let json = serde_json::from_reader::<_, serde_json::Value>(Denied).unwrap_err();
    let error = f.handle.failure(io::Error::other(json));
    let detail = serde_json::to_value(error.io.as_ref().unwrap()).unwrap();
    assert_eq!(detail["cause"]["type"], "json");
    assert_eq!(detail["cause"]["native_code"], 5);
    let returned = error.to_error(crate::package::diagnostics::FailureComponent::Video);
    let original = f.handle.0.worker.fault_outcome().error.unwrap();
    assert_eq!(serde_json::to_value(original.cause().failure).unwrap(),
        serde_json::to_value(returned.cause().failure).unwrap());
    // A subsequent owner failure cannot displace the already reported cause.
    let generic = f.handle.failure(invalid());
    assert_ne!(serde_json::to_value(generic.to_error(crate::package::diagnostics::FailureComponent::Video).cause().failure).unwrap(),
        serde_json::to_value(original.cause().failure).unwrap());
    assert_eq!(serde_json::to_value(f.handle.0.worker.fault_outcome().error.unwrap().cause().failure).unwrap(),
        serde_json::to_value(original.cause().failure).unwrap());
}

#[test]
fn finished_owner_rejects_registration_at_zero_and_nonzero_generations() {
    use crate::package::{ArtifactKind, journal::JournalFile};
    for generation in [0, 1] {
        let f = Fixture::new();
        let root = f.root.join("reserved-owner");
        fs::create_dir(&root).unwrap(); fs::create_dir(root.join("raw")).unwrap();
        let frames = JournalFile::create(StreamId::Frames, root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri())).unwrap();
        let mut owner = Owner::start(&root, &f.handle.0.worker, f.journal.as_ref().unwrap().recorder(), super::super::pipeline::channel::channel(Default::default()).0, super::super::pipeline::channel::channel(Default::default()).0).unwrap();
        let handle = owner.handle();
        if generation != 0 {
            handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
        }
        f.handle.0.worker.fixture_repair_ready(); f.handle.0.worker.begin_repair().unwrap();
        frames.finish().unwrap();
        owner.finish(&mut []).unwrap();
        assert_eq!(handle.fixture_registration_state().unwrap(), (generation, true));
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), ..f.receipt.boundary };
        assert!(handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, None).is_err());
        assert_eq!(handle.fixture_registration_state().unwrap(), (generation, true));
        assert!(!root.join("live_repair").exists());
    }
}

#[test]
fn concurrent_fixture_publications_expose_both_complete_groups() {
    let f = Fixture::new();
    let (a, first_row, _) = handoff_fixture(&f, MonitorId(1), SegmentId(1));
    let (b, second_row, _) = handoff_fixture(&f, MonitorId(2), SegmentId(1));
    thread::scope(|scope| {
        let handle = &f.handle;
        let first = scope.spawn(move || {
            handle.0.worker.bind_correction_input(CorrectionOwner::History);
            handle.register_video(&a, &[first_row], 0)
        });
        let second = scope.spawn(move || {
            handle.0.worker.bind_correction_input(CorrectionOwner::Video);
            handle.register_video(&b, &[second_row], 0)
        });
        first.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
        second.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
    });
    let state = f.handle.0.registration.lock().unwrap();
    assert_eq!(state.frames.unwrap().rows, 2);
    assert!(!state.fixture_failed);
    drop(state);
    let mut progress = bundles::Progress::default();
    f.drain_mp4(&mut progress);
    f.handle.0.worker.fixture_repair_handoff();
    for monitor in [MonitorId(1), MonitorId(2)] {
        let (_, mut rows) = f.handle.fixture_segment_rows(&progress, monitor, SegmentId(1))
            .unwrap_or_else(|error| panic!("monitor {monitor:?}: {error}"));
        let row = rows.next(&|| Ok(())).unwrap().unwrap();
        let id = FrameId { monitor, epoch: CaptureEpoch(1), sequence: FrameSequence(1) };
        assert_eq!(row["frame_id"], serde_json::to_value(id).unwrap());
        assert_eq!(row["monitor"], serde_json::to_value(monitor).unwrap());
        assert!(rows.next(&|| Ok(())).unwrap().is_none());
    }
}

#[test]
fn new_media_reads_only_the_new_suffix_while_an_old_source_is_pending() {
    let f = Fixture::new(); f.read(0,0,true);
    let mut progress = bundles::Progress::default();
    for monitor in [MonitorId(1), MonitorId(2)] {
        let (summary,mut row,path) = handoff_fixture(&f, monitor, SegmentId(1));
        row.source_t_us = Some(SessionTimeUs(i64::MAX-1));
        row.source_uncertainty_us = None;
        f.handle.register_video(&summary,&[row],0).unwrap_or_else(|e| panic!("{e}"));
        let snapshot = f.handle.snapshot(false).unwrap();
        assert!(f.process(&snapshot,&mut progress).unwrap().pending());
        assert_eq!(progress.pending_rows,0, "a new publication must not rescan old pending rows");
        fs::remove_file(&path).unwrap();
    }
    let baseline = progress.pending_rows;
    f.event(50,150); f.read(160,160,false);
    let snapshot = f.handle.snapshot(false).unwrap();
    assert!(f.process(&snapshot,&mut progress).unwrap().pending());
    assert!(progress.pending_rows > baseline, "a late event checks current rows without a media arrival");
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
fn r17_png_live_mixed_keeps_row_identity() {
    let f = Fixture::new();
    f.read(0, 0, true);
    f.event(120, 250);
    f.read(260, 260, false);
    f.read(310, 310, true);
    let mut progress = ImageProgress::default();
    let file = format!("raw/images/{:064x}.png", 1);
    // One file, two captures in the new grant and two requiring replay.
    for (seq, at) in [(1, 320), (2, 150), (3, 100), (4, 330)] {
        append_png_provenance(&f, png_occurrence(seq, &file, at));
    }
    assert_eq!(f.correct_images(&mut progress, 4).unwrap(), ImageCorrection::Complete);
    assert!(!f.delivered(frame(1, 320).id));
    assert!(f.delivered(frame(2, 150).id));
    assert!(!f.delivered(frame(3, 100).id));
    assert!(!f.delivered(frame(4, 330).id));
    #[cfg(feature = "dev-log")]
    {
        let log = crate::devlog::capture_fixture(|| progress.report_operations());
        let report = log.lines().find(|line| line.contains("action=png_passes")).unwrap();
        for metric in ["checked: 4,", "prefix_hits: 1,", "prefix_captures: 2,", "prefix_fallbacks: 1,",
            "source_orders: 1,", "mixed: 1,", "covered_rows: 2,", "earlier_rows: 2,"] {
            assert!(report.contains(metric), "{report}");
        }
    }
}

#[test]
fn r17_png_live_prefix_refresh_and_late_withdrawal() {
    let f = Fixture::new();
    f.read(0, 0, true);
    let mut progress = ImageProgress::default();
    let file = format!("raw/images/{:064x}.png", 1);
    append_png_provenance(&f, png_occurrence(1, &file, 50));
    assert_eq!(f.correct_images(&mut progress, 1).unwrap(), ImageCorrection::Complete);
    assert!(!f.delivered(frame(1, 50).id));
    // Deliver a prohibition after the pass snapshot but before its permission
    // decision. The refreshed prefix must invalidate the previous shortcut.
    append_png_provenance(&f, png_occurrence(2, &file, 70));
    let capture = Capture { observer_qpc: f.receipt.clock.origin_qpc,
        frequency: f.receipt.clock.qpc_frequency, recorder: f.journal.as_ref().unwrap().recorder() };
    progress.fixture_before_decision(move |_| {
        capture.append(QpcTick(100), Source::Transition {
            foreground: true, prohibited: Some(true), source_tick: None, anchor: None,
            bounds: Some((QpcTick(40), QpcTick(40))),
        });
        assert!(!capture.recorder.failed());
        Ok(())
    });
    assert_eq!(f.correct_images(&mut progress, 2).unwrap(), ImageCorrection::Complete);
    assert!(f.delivered(frame(2, 70).id));
    #[cfg(feature = "dev-log")]
    {
        let log = crate::devlog::capture_fixture(|| progress.report_operations());
        let report = log.lines().find(|line| line.contains("action=png_passes")).unwrap();
        for metric in ["provenance_opens: 1,", "evidence_opens: 1,", "prefix_hits: 1,", "prefix_captures: 1,", "prefix_fallbacks: 1,",
            "checked: 2,", "source_orders: 1,", "prefix_us: "] {
            assert!(report.contains(metric), "{report}");
        }
    }
    // Normal history dispatch must revisit the previously accepted occurrence.
    let mut history = cache::History::default();
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    f.correct_images(&mut progress, 2).unwrap();
    assert!(f.delivered(frame(1, 50).id));
}

#[test]
fn late_transition_rechecks_png_before_the_closed_epoch_end_without_a_live_index() {
    let mut history = cache::History::default();
    let f = Fixture::new();
    let capture = Capture { observer_qpc: f.receipt.clock.origin_qpc, frequency: f.receipt.clock.qpc_frequency, recorder: f.journal.as_ref().unwrap().recorder() };
    f.event(10, 10);
    capture.append(QpcTick(40), Source::Snapshot {
        read: Read { clock: f.receipt.clock, before: QpcTick(40), after: QpcTick(40) }, admission: 1,
        permission: Bounds::new(SessionTimeUs(0), SessionTimeUs(40)), generation: Some(1),
    });
    f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(30))).unwrap_or_else(|error| panic!("{error}"));
    let file = format!("raw/images/{}.png", "e".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap();
    fs::write(f.root.join(&file), b"png fixture").unwrap();
    append_png_provenance(&f, png_occurrence(1, &file, 15));
    let mut progress = ImageProgress::default();
    f.correct_images(&mut progress, 1).unwrap();
    assert!(f.root.join(&file).exists());
    // The later receipt invalidates the snapshot's inference about time 10.
    // The new transition's own time is already outside the closed domain.
    f.event(35, 50);
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    f.correct_images(&mut progress, 1).unwrap();
    assert!(f.delivered(frame(1, 15).id));
    assert!(f.root.join(file).exists());
    assert!(!f.handle.0.root.join("history-cache").try_exists().unwrap());
}

#[test]
fn late_boundary_rechecks_elevated_png_without_video_after_source_handoff() {
    let f = Fixture::new();
    let mut history = cache::History::default();
    let mut progress = ImageProgress::default();
    let raw = Capture { observer_qpc: f.receipt.clock.origin_qpc, frequency: f.receipt.clock.qpc_frequency,
        recorder: f.journal.as_ref().unwrap().recorder() };
    let elevated = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(100), time: SessionTimeUs(100) };
    let ordinary = AdmissionBoundary { epoch: AdmissionEpoch(3), qpc: QpcTick(200), time: SessionTimeUs(200) };
    for (boundary, source, end) in [
        (f.receipt.boundary, SelectedSourceKind::Ordinary, 100),
        (elevated, SelectedSourceKind::Elevated, 200),
        (ordinary, SelectedSourceKind::Ordinary, 300),
    ] {
        f.handle.fixture_epoch(boundary, source, None).unwrap_or_else(|e| panic!("{e}"));
        f.handle.fixture_epoch(boundary, source, Some(SessionTimeUs(end))).unwrap_or_else(|e| panic!("{e}"));
    }
    raw.append(QpcTick(110), Source::Boundary { admission: 2, at: QpcTick(100), allowed: true });
    raw.append(QpcTick(165), Source::Boundary { admission: 2, at: QpcTick(160), allowed: true });
    let file = format!("raw/images/{}.png", "e".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap();
    fs::write(f.root.join(&file), b"shared").unwrap();
    let uses = [(1, 119), (2, 120), (3, 159), (4, 160), (5, 210)];
    for (seq, at) in uses {
        let mut row = png_occurrence(seq, &file, at);
        row["admission_epoch"] = if at < 200 { 2.into() } else { 3.into() };
        if at < 200 { row["capture_source"] = "elevated".into(); }
        row["published"] = (seq != 3).into();
        append_png_provenance(&f, row);
    }
    f.correct_images(&mut progress, 5).unwrap();
    for (seq, at) in uses { assert!(!f.delivered(frame(seq, at).id)); }
    raw.append(QpcTick(290), Source::Boundary { admission: 2, at: QpcTick(120), allowed: false });
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    f.correct_images(&mut progress, 5).unwrap();
    for (seq, at) in uses {
        assert_eq!(f.delivered(frame(seq, at).id), (120..160).contains(&at));
    }
    assert_eq!(fs::read(f.root.join(file)).unwrap(), b"shared");
}

#[test]
fn later_epoch_does_not_reopen_a_completed_png_prefix() {
    let f = Fixture::new();
    f.read(0, 0, true);
    f.read(100, 100, true);
    f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100)))
        .unwrap_or_else(|e| panic!("{e}"));
    let file = format!("raw/images/{}.png", "c".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap();
    fs::write(f.root.join(&file), b"png fixture").unwrap();
    append_png_provenance(&f, png_occurrence(1, &file, 50));
    let mut progress = ImageProgress::default();
    assert_eq!(f.correct_images(&mut progress, 1).unwrap(), ImageCorrection::Complete);
    let path = f.root.join("raw/image_provenance.jsonl");
    let prefix = crate::package::journal::ReadablePrefix { rows: 1, bytes: fs::metadata(&path).unwrap().len() };
    let next = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(100), time: SessionTimeUs(100) };
    f.handle.fixture_epoch(next, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
    // A re-open, even with zero selected rows, would fail during this pass.
    let saved = path.with_extension("saved");
    fs::rename(&path, &saved).unwrap();
    let result = f.handle.correct_images(f.receipt.clock, &mut progress, prefix, |_| panic!("unexpected rewrite"));
    fs::rename(saved, path).unwrap();
    assert_eq!(result.unwrap(), ImageCorrection::Complete);
    append_png_provenance(&f, png_occurrence(2, &file, 60));
    f.correct_images(&mut progress, 2).unwrap();
    assert_eq!(progress.sequence(), 2);
    assert!(f.handle.withdraw_capture(frame(1, 50).id, SessionTimeUs(50)).unwrap());
    let bytes = fs::metadata(f.root.join("raw/image_provenance.jsonl")).unwrap().len();
    let mut revoked = std::collections::HashSet::new();
    f.handle.correct_images(f.receipt.clock, &mut progress, crate::package::journal::ReadablePrefix { rows: 2, bytes },
        |batch| { revoked.extend(batch.frames); Ok(()) }).unwrap();
    assert!(revoked.contains(&frame(1, 50).id));
    assert!(!revoked.contains(&frame(2, 60).id));
}

#[test]
fn png_suffix_reports_each_withdrawn_use_of_a_shared_digest() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let file = format!("raw/images/{}.png", "c".repeat(64));
    fs::write(f.root.join(&file), b"png fixture").unwrap();
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let mut progress = ImageProgress::default();
    f.correct_images(&mut progress,1).unwrap();
    assert!(!f.handle.0.root.join("touched-png").exists());
    assert!(!f.handle.0.root.join("snapshots").exists());
    assert_eq!(progress.sequence(),1);
    // Same digest, new occurrence without any change to admission revisions.
    let revisions = f.policy.event_revision();
    append_png_provenance(&f,png_occurrence(2,&file,60));
    assert_eq!(revisions,f.policy.event_revision());
    f.handle.withdraw_capture(frame(1, 50).id, SessionTimeUs(50)).unwrap();
    let bytes = fs::metadata(f.root.join("raw/image_provenance.jsonl")).unwrap().len();
    let mut revoked = std::collections::HashSet::new();
    f.handle.correct_images(f.receipt.clock, &mut progress, crate::package::journal::ReadablePrefix { rows: 2, bytes },
        |batch| { revoked.extend(batch.frames); Ok(()) }).unwrap();
    assert!(revoked.contains(&frame(1, 50).id));
    assert!(!revoked.contains(&frame(2, 60).id));
    assert!(f.root.join(&file).exists(), "ingest all new protectors before reducing a digest");
    f.handle.withdraw_capture(frame(2, 60).id, SessionTimeUs(60)).unwrap();
    f.correct_images(&mut progress,2).unwrap();
    assert!(f.delivered(frame(2, 60).id));
    assert!(f.root.join(&file).exists(), "withdrawal precedes the timed file cleanup");
    assert_eq!(progress.sequence(),2);
}
#[test]
fn png_legacy_elevated_evidence_has_no_ordinary_frame_to_withdraw() {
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
    let mut progress = ImageProgress::default();
    progress.fixture_connect(&f.handle);
    f.handle.withdraw_capture(frame(1, 50).id, SessionTimeUs(50)).unwrap();
    f.handle.withdraw_capture(frame(2, 50).id, SessionTimeUs(50)).unwrap();
    f.correct_images(&mut progress,4).unwrap();
    assert!(f.root.join(kept).exists()); assert!(f.root.join(removed).exists());
}
#[test]
fn png_epoch_arrival_revisits_pending_without_treating_registration_as_permission() {
    for (source, prohibited) in [(SelectedSourceKind::Ordinary, false), (SelectedSourceKind::Ordinary, true),
        (SelectedSourceKind::Elevated, false), (SelectedSourceKind::Elevated, true)] {
        let f = Fixture::new();
        f.read(0, 0, true);
        f.read(100, 100, true);
        // Both snapshots belong to epoch 1. The next admission starts without
        // a ban. Only the second case adds a prohibition before capture.
        if prohibited {
            let raw = Capture { observer_qpc: f.receipt.clock.origin_qpc, frequency: f.receipt.clock.qpc_frequency,
                recorder: f.journal.as_ref().unwrap().recorder() };
            raw.append(QpcTick(160), Source::Transition { foreground: true, prohibited: Some(true),
                source_tick: None, anchor: None, bounds: Some((QpcTick(120), QpcTick(120))) });
        }
        let file = format!("raw/images/{}.png", "f".repeat(64));
        fs::create_dir(f.root.join("raw/images")).unwrap();
        fs::write(f.root.join(&file), b"fixture").unwrap();
        let id = frame(1, 150).id;
        let mut row = png_occurrence(1, &file, 150);
        row["admission_epoch"] = 2.into();
        row["capture_source"] = serde_json::to_value(source).unwrap();
        row["published"] = true.into();
        append_png_provenance(&f, row);
        let mut progress = ImageProgress::default();
        assert_eq!(f.correct_images(&mut progress, 1).unwrap(), ImageCorrection::Pending(WaitFor::epoch()));
        assert!(f.root.join(&file).exists());
        assert!(!f.delivered(id));

        f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100)))
            .unwrap_or_else(|error| panic!("{error}"));
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100),
            qpc: QpcTick(100), ..f.receipt.boundary };
        f.handle.fixture_epoch(opening, source, Some(SessionTimeUs(200)))
            .unwrap_or_else(|error| panic!("{error}"));
        let result = f.correct_images(&mut progress, 1).unwrap();
        let delivered = f.delivered(id);
        assert_eq!(result, ImageCorrection::Complete, "prohibited={prohibited}");
        assert_eq!(progress.pending_rows, 1, "prohibited={prohibited}");
        assert_eq!(progress.evaluated, 2, "prohibited={prohibited}");
        assert_eq!(progress.withdrawn(id), prohibited, "epoch 2 local withdrawal, delivered={delivered}");
        assert_eq!(delivered, prohibited, "epoch 2 Frames delivery");
        assert!(f.root.join(&file).exists(), "PNG cleanup belongs to finalization");
    }
}
#[test]
fn png_equal_starts_keep_distinct_ends_and_individual_withdrawals() {
    let f = Fixture::new();
    f.read(0, 0, true);
    f.read(100, 100, true);
    let digest = format!("raw/images/{:064x}.png", 1);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    fs::write(f.root.join(&digest), b"shared").unwrap();
    // Two identities at [50,50], then [50,150], then a repeated use of
    // the first frame. The late transition must affect only the wider use.
    for seq in 1..=4 {
        let mut row = png_occurrence(seq, &digest, if seq == 3 { 100 } else { 50 });
        if seq == 3 { row["source_uncertainty_us"] = 50.into(); }
        if seq == 4 { row["frame_id"] = serde_json::to_value(frame(1, 50).id).unwrap(); }
        append_png_provenance(&f, row);
    }
    let mut progress = ImageProgress::default();
    let mut history = cache::History::default();
    assert_eq!(f.correct_images(&mut progress, 4).unwrap(), ImageCorrection::Complete);
    for seq in 1..=3 { assert!(!f.delivered(frame(seq, 0).id)); }
    f.event(120, 200);
    f.read(210, 210, false);
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    assert_eq!(f.correct_images(&mut progress, 4).unwrap(), ImageCorrection::Complete);
    for seq in 1..=3 {
        let delivered = f.delivered(frame(seq, 0).id);
        println!("PERF_LAST phase=png_equal_start id={seq} expected={} actual={delivered}", seq == 3);
        assert_eq!(delivered, seq == 3);
    }
    // Drain the owner's own notification before isolating the next command.
    f.correct_images(&mut progress, 4).unwrap();
    let before = progress.evaluated;
    assert!(f.handle.withdraw_capture(frame(1, 50).id, SessionTimeUs(50)).unwrap());
    f.correct_images(&mut progress, 4).unwrap();
    let evaluated = progress.evaluated - before;
    println!("PERF_LAST phase=png_repeated expected=2 actual={evaluated} shared={}", f.root.join(&digest).is_file());
    assert_eq!(evaluated, 2);
    assert!(progress.withdrawn(frame(1, 50).id));
    assert!(!progress.withdrawn(frame(2, 50).id));
    assert!(f.root.join(&digest).is_file());
}

#[test]
fn png_mixed_fences_keep_the_domain_of_each_admission() {
    let f = Fixture::new();
    f.read(0, 0, true);
    f.read(50, 50, true);
    f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100)))
        .unwrap_or_else(|error| panic!("{error}"));
    let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100),
        qpc: QpcTick(100), ..f.receipt.boundary };
    f.handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, None).unwrap_or_else(|error| panic!("{error}"));
    let file = format!("raw/images/{:064x}.png", 1);
    let future = i64::MAX - 2;
    // The identical boundary tick is outside the first domain and inside
    // the second. Pending captures in between must keep their own positions.
    for (index, (admission, source)) in [(2_u64, future), (1, 50), (2, 100), (1, 100),
        (2, future), (2, 150), (1, 99)].into_iter().enumerate() {
        let mut row = png_occurrence(index as u64 + 1, &file, source);
        row["admission_epoch"] = admission.into();
        append_png_provenance(&f, row);
    }
    let mut progress = ImageProgress::default();
    let result = f.correct_images(&mut progress, 7).unwrap();
    let expected = ImageCorrection::Pending(WaitFor { epoch_registration: true, fence: Some(SessionTimeUs(future + 1)) });
    println!("PERF_LAST phase=png_domains expected_pending=true exact_pending={} evaluated={} cursor={}",
        result == expected, progress.evaluated, progress.sequence());
    assert_eq!(result, expected);
    assert_eq!(progress.evaluated, 7);
    for seq in 1..=7 {
        let id = frame(seq, 0).id;
        let actual = progress.withdrawn(id);
        let delivered = f.delivered(id);
        println!("PERF_LAST phase=png_domain_capture sequence={seq} expected={} actual={actual} delivered={delivered}", seq == 4);
        assert_eq!(actual, seq == 4, "capture {seq}");
        assert_eq!(delivered, seq == 4, "Frames {seq}");
    }
    assert_eq!(progress.sequence(), 7);
}

#[test]
fn png_cursor_rejects_truncated_committed_suffix_without_advancing_it() {
    use std::io::Write;
    let f = Fixture::new(); f.read(0,0,true);
    let file = format!("raw/images/{}.png", "a".repeat(64));
    append_png_provenance(&f,serde_json::json!({"seq":1,"file":file,"capture_source":"elevated","published":true}));
    let mut progress = ImageProgress::default();
    f.correct_images(&mut progress,1).unwrap();
    let prefix = crate::package::journal::ReadablePrefix { rows: 1, bytes: fs::metadata(f.root.join("raw/image_provenance.jsonl")).unwrap().len() };
    let mut output = fs::OpenOptions::new().append(true).open(f.root.join("raw/image_provenance.jsonl")).unwrap();
    output.write_all(b"{\"seq\":2").unwrap(); output.sync_all().unwrap();
    assert!(f.handle.correct_images(f.receipt.clock, &mut progress, prefix, |_| Ok(Default::default())).is_ok(), "an incomplete tail is outside the committed prefix");
    assert!(f.handle.correct_images(f.receipt.clock, &mut progress,
        crate::package::journal::ReadablePrefix { bytes: prefix.bytes + 1, ..prefix }, |_| Ok(Default::default())).is_err());
    assert!(f.correct_images(&mut progress,2).is_err());
    assert_eq!(progress.sequence(),1);
}

#[test]
fn real_png_worker_consumes_fast_and_dedup_provenance_without_revision_change() {
    use super::super::{readback::fixture_pixels, still_png::{Worker, Priority, Outcome}};
    use crate::package::metadata::{AttemptLayout, PngCounters};
    let f = Fixture::new(); f.read(0,0,true); f.read(1,1,true);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    let layout = AttemptLayout::still_fixture(f.root.clone());
    let (inbox,_rows,mut worker) = Worker::new(1); worker.attach_live(&f.policy).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(worker.fixture_correct_images(&f.handle.0.worker).unwrap_or_else(|error| panic!("{error}")),0);
    let mut counters = PngCounters::default();
    for sequence in 1..=2 {
        let before = f.policy.event_revision();
        let mut pixels = fixture_pixels(1); // Identical pixels exercise the real dedup branch.
        pixels.metadata.source_t_us = SessionTimeUs(50);
        pixels.metadata.recv_t_us = SessionTimeUs(51);
        pixels.metadata.source_uncertainty_us = Some(UncertaintyUs(0));
        let ticket = inbox.request(pixels,Priority::BeforeSeen,true).unwrap();
        worker.fixture_step(&layout,&f.handle.0.worker,&mut counters);
        assert!(matches!(ticket.poll(),Some(Outcome::Saved { reused, .. }) if reused == (sequence == 2)));
        assert_eq!(before,f.policy.event_revision());
        assert_eq!(worker.fixture_correct_images(&f.handle.0.worker).unwrap_or_else(|error| panic!("{error}")),sequence);
    }

    // Identical pixels from a different, prohibited capture cannot reuse the
    // file that the two permitted requests already reference.
    f.event(120, 250);
    f.read(260, 260, false);
    f.read(310, 310, true);
    f.read(311, 311, true);
    let mut pixels = fixture_pixels(1);
    pixels.metadata.id.sequence = FrameSequence(3);
    pixels.metadata.source_t_us = SessionTimeUs(150);
    pixels.metadata.recv_t_us = SessionTimeUs(330);
    let provenance = f.root.join("raw/image_provenance.jsonl");
    let before = fs::read(&provenance).unwrap();
    let ticket = inbox.request(pixels, Priority::BeforeSeen, true).unwrap();
    worker.fixture_step(&layout, &f.handle.0.worker, &mut counters);
    assert!(matches!(ticket.poll(), Some(Outcome::Dropped(super::super::still_png::Dropped::ApprovalSuppressed))));
    assert_eq!(fs::read(provenance).unwrap(), before);
    assert_eq!(counters.deduplicated_jobs, 1);
    assert_eq!(fs::read_dir(f.root.join("raw/images")).unwrap().count(), 1);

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
        assert!(matches!(f.correct_images(&mut progress,count).unwrap(),ImageCorrection::Pending(_)));
        let read = progress.pending_rows;
        let evaluated = progress.evaluated;
        let unique = format!("raw/images/{}.png","b".repeat(64));
        append_png_provenance(&f,serde_json::json!({"seq":count+1,"file":unique,"capture_source":"elevated","published":true}));
        f.correct_images(&mut progress,count+1).unwrap();
        assert_eq!(progress.pending_rows,read,"a new independent occurrence does not visit old pending rows");
        assert_eq!(progress.evaluated,evaluated+1);
    }
}
#[test]
fn png_withdrawal_during_decision_preserves_the_next_wake() {
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let file = format!("raw/images/{}.png","a".repeat(64));
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let mut progress = ImageProgress::default();
    progress.fixture_before_decision(|owner| owner.withdraw_capture(frame(1, 50).id, SessionTimeUs(50)).map(|_| ()));
    f.correct_images(&mut progress,1).unwrap();
    assert!(f.handle.images_dirty(&progress), "withdrawal during evaluation must wake the following pass");
    f.correct_images(&mut progress,1).unwrap();
    assert!(!f.handle.images_dirty(&progress));
}
#[test]
fn png_partial_ingestion_failure_never_commits_ingestion_cursor() {
    let f = Fixture::new(); let file = format!("raw/images/{}.png","a".repeat(64));
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let mut progress = ImageProgress::default();
    progress.fixture_after_occurrence(|_| Err(io::Error::other("fixture ingestion boundary failure")));
    let error = f.correct_images(&mut progress,1).unwrap_err();
    assert_eq!(error.to_string(),"fixture ingestion boundary failure");
    assert_eq!(progress.sequence(),0);
    assert_eq!(progress.evaluated, 0);
}
fn fixture_impact(owner: &Handle, changes: cache::Changes, epoch: u64) -> io::Result<bundles::Impact> {
    let (batch, remainder) = changes.batch(&owner.snapshot(false)?)?;
    assert!(remainder.is_none());
    Ok(batch.impact(epoch, owner.0.registration.lock().unwrap().fixture_epochs.entries.get(&AdmissionEpoch(epoch))))
}
#[test]
fn live_adoption_keeps_registration_and_later_event_impacts_separate() {
    let mut history = cache::History::default();
    let f = Fixture::new();
    let mut png = ImageProgress::default();
    png.fixture_connect(&f.handle);
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    // The epoch and raw-history change are delivered separately to PNG.
    let first = f.handle.0.registration.lock().unwrap().fixture_epochs.changes.take().unwrap();
    assert!(matches!(fixture_impact(&f.handle, first, 1).unwrap(), bundles::Impact::From(SessionTimeUs(i64::MIN))));
    f.event(120, 200);
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    let (video, png) = {
        let mut registry = f.handle.0.registration.lock().unwrap();
        (registry.fixture_epochs.changes.take().unwrap(), png.receive_updates().0.unwrap())
    };
    assert!(matches!(fixture_impact(&f.handle, video, 1).unwrap(), bundles::Impact::From(SessionTimeUs(120))));
    assert!(matches!(fixture_impact(&f.handle, png, 1).unwrap(), bundles::Impact::From(SessionTimeUs(120))));
    f.read(201, 202, true);
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    let scoped = f.handle.0.registration.lock().unwrap().fixture_epochs.changes.take().unwrap();
    assert!(matches!(fixture_impact(&f.handle, scoped, 1).unwrap(), bundles::Impact::From(SessionTimeUs(i64::MIN))));
    assert!(matches!(fixture_impact(&f.handle, video, 1).unwrap(), bundles::Impact::From(SessionTimeUs(120))));
    assert!(!f.handle.0.root.join("history-cache").try_exists().unwrap());
}

#[test]
fn newer_open_without_prior_close_defers_only_the_incomplete_epoch() {
    let mut history = cache::History::default();
    let f = Fixture::new();
    let next = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100),
        qpc: QpcTick(100) };
    f.handle.fixture_epoch(next, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    assert!(matches!(f.handle.fixture_epoch_value(f.receipt.boundary.epoch),
        Err(error) if error.kind() == io::ErrorKind::NotFound));
    assert_eq!(f.handle.fixture_epoch_value(next.epoch).unwrap().start, next.time);
}

#[test]
fn attempt_notification_uses_registered_source_and_skips_missing_admissions() {
    let mut history = cache::History::default();
    let f = Fixture::new();
    let mut start = f.receipt.boundary;
    for (epoch, kind) in [(2, SelectedSourceKind::Ordinary), (4, SelectedSourceKind::Elevated),
        (6, SelectedSourceKind::Ordinary), (8, SelectedSourceKind::Ordinary)] {
        let end = SessionTimeUs(epoch * 10);
        let prior = f.handle.fixture_epoch_value(start.epoch).unwrap();
        f.handle.fixture_epoch(start, prior.source, Some(end)).unwrap_or_else(|e| panic!("{e}"));
        start = AdmissionBoundary { epoch: AdmissionEpoch(epoch as u64), time: end, qpc: QpcTick(end.0) };
        f.handle.fixture_epoch(start, kind, None).unwrap_or_else(|e| panic!("{e}"));
    }
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    let registrations = f.handle.0.registration.lock().unwrap().fixture_epochs.changes.take().unwrap();
    assert!(matches!(fixture_impact(&f.handle, registrations, 5).unwrap(), bundles::Impact::Unchanged));
    f.event(10, 95);
    f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
    let changed = f.handle.0.registration.lock().unwrap().fixture_epochs.changes.take().unwrap();
    assert!(matches!(fixture_impact(&f.handle, changed, 4).unwrap(), bundles::Impact::From(SessionTimeUs(10))));
    assert!(matches!(fixture_impact(&f.handle, changed, 6).unwrap(), bundles::Impact::From(SessionTimeUs(10))));
    assert!(matches!(fixture_impact(&f.handle, changed, 5).unwrap(), bundles::Impact::Unchanged));
}

#[test]
fn png_epoch_dispatch_before_ingestion_is_caught_by_new_occurrence_evaluation() {
    let mut history = cache::History::default();
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let snapshot = f.handle.snapshot(false).unwrap(); f.advance(&mut history, &snapshot).unwrap();
    f.event(120,200); f.read(210,210,false);
    // Publish the real invalidation before any PNG dependency exists.
    let snapshot = f.handle.snapshot(false).unwrap(); f.advance(&mut history, &snapshot).unwrap();
    let file = format!("raw/images/{}.png","a".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap(); fs::write(f.root.join(&file),b"fixture").unwrap();
    append_png_provenance(&f,png_occurrence(1,&file,150));
    let earlier = format!("raw/images/{}.png", "b".repeat(64));
    fs::write(f.root.join(&earlier), b"earlier").unwrap();
    append_png_provenance(&f,png_occurrence(2,&earlier,50));
    let mut progress = ImageProgress::default();
    f.correct_images(&mut progress,2).unwrap();
    assert!(f.delivered(frame(1,150).id));
    assert!(f.root.join(file).exists());
    assert_eq!(fs::read(f.root.join(earlier)).unwrap(), b"earlier");
    assert!(!f.delivered(frame(2,50).id));
}

#[test]
fn png_pass_delivers_exact_revoked_frames_and_propagates_journal_failure() {
    let f = Fixture::new(); f.read(0,0,true);
    let file = format!("raw/images/{:064x}.png", 1);
    append_png_provenance(&f,png_occurrence(1,&file,50));
    let id = frame(1,50).id;
    let mut progress = ImageProgress::default();
    progress.fixture_connect(&f.handle);
    f.handle.withdraw_capture(id, SessionTimeUs(50)).unwrap();
    let bytes = fs::metadata(f.root.join("raw/image_provenance.jsonl")).unwrap().len();
    let result = f.handle.correct_images(f.receipt.clock, &mut progress, crate::package::journal::ReadablePrefix { rows: 1, bytes }, |revoked| {
        assert_eq!(revoked.files, [file.clone()].into());
        assert_eq!(revoked.frames, [id].into());
        Err(io::Error::other("closed Stills writer"))
    });
    assert!(result.is_err());
    assert_eq!(progress.sequence(), 0);
}
#[test]
fn withdrawal_fifo_pressure_preserves_the_sealed_capture_decision() {
    use crate::package::revocation::history::{Permission, PermissionBatch};
    use super::super::pipeline::{Dispatcher, channel::CAPACITY};
    for pressure in 0..=2 {
        let mut f = Fixture::new();
        let dispatcher = Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
        f.handle.0.worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
        let mut lane = dispatcher.pipeline.notifier().connect_video_withdrawals(MonitorId(1)).unwrap();
        let mut png = ImageProgress::default();
        png.fixture_connect(&f.handle);
        let mut mp4 = bundles::Progress::default();
        f.read(0,0,true);
        f.read(100,100,true);
        let (summary, mut row, _) = handoff_fixture(&f, MonitorId(1), SegmentId(1));
        row.source_t_us = Some(SessionTimeUs(120));
        row.capture_recv_t_us = Some(SessionTimeUs(121));
        let target = row.frame_id.unwrap();
        f.handle.register_video(&summary, &[row], 0).unwrap_or_else(|error| panic!("{error}"));
        f.event(110,200);
        f.read(210,210,false);
        f.read(300,300,true);
        f.read(400,400,true);
        assert!(f.handle.withdraw_capture(target, SessionTimeUs(120)).unwrap());
        if pressure != 0 {
            let epoch = f.handle.0.registration.lock().unwrap().fixture_epochs.entries[&AdmissionEpoch(1)];
            for n in 0..CAPACITY {
                let (next, _, _) = handoff_fixture(&f, MonitorId(1), SegmentId(n as u32 + 2));
                f.handle.record_segment(next).unwrap();
                f.handle.0.png_updates.get().unwrap().send(RepairUpdate::Epoch(epoch));
                if pressure == 2 {
                    assert!(f.handle.withdraw_capture(frame(n as u64 + 10, 120).id, SessionTimeUs(120)).unwrap());
                }
            }
        }
        f.handle.0.worker.request_stop();
        f.handle.0.fixture_frames.lock().unwrap().take().unwrap().finish().unwrap();
        f.handle.0.mp4_withdrawals.get().unwrap().close();
        f.handle.0.mp4_updates.get().unwrap().close();
        #[cfg(feature = "dev-log")]
        {
            assert_eq!(f.mp4_updates.lock().unwrap().counts().evicted, if pressure == 0 { 0 } else { 2 });
            assert_eq!(f.withdrawals.lock().unwrap().counts().evicted, if pressure == 2 { 1 } else { 0 });
            assert_eq!(f.handle.0.png_withdrawals.get().unwrap().counts().evicted, if pressure == 2 { 1 } else { 0 });
        }
        let mut inventory = false;
        let mut prefix = false;
        let mut input = f.mp4_updates.lock().unwrap();
        while let Ok(update) = input.try_recv() {
            match &update {
                BundleUpdate::Published(segment) => inventory |= segment.segment == summary.segment,
                BundleUpdate::Prefix { .. } => prefix = true,
                _ => panic!("unexpected handoff"),
            }
            mp4.receive(update);
        }
        drop(input);
        assert_eq!((inventory, prefix), (pressure == 0, pressure == 0));
        f.drain_mp4(&mut mp4);
        let video = std::iter::from_fn(|| lane.try_recv().ok()).map(|w| w.id).collect::<Vec<_>>();
        let accepted = png.finish();
        let closed = mp4.finish(false);
        for id in [target, frame(CAPACITY as u64 + 9, 120).id] {
            let expected = if id == target { pressure != 2 } else { pressure == 2 };
            assert_eq!(f.delivered(id), expected);
            assert_eq!(video.contains(&id), expected);
            assert_eq!(accepted.contains(id), expected);
            assert_eq!(closed.contains(id), expected);
        }

        // Even when every copy was evicted, the sealed late event still bans
        // the first use. The other reference to the same digest remains valid.
        let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary,
            span: Span::new(SessionTimeUs(0), SessionTimeUs(500)).unwrap() };
        let request = |t| Permission::Capture(Bounds::new(SessionTimeUs(t), SessionTimeUs(t)).unwrap());
        let late = Capture { observer_qpc: f.receipt.clock.origin_qpc, frequency: f.receipt.clock.qpc_frequency,
            recorder: f.journal.as_ref().unwrap().recorder() };
        let sealed = f.journal.take().unwrap().seal().unwrap();
        let batch = sealed.with_source(f.receipt.clock, &f.root.join("sealed-source"), &|| Ok(()), |source| {
            assert!(sealed.revision() > 0);
            assert_eq!(source.revision(), sealed.revision());
            source.with_resolved(1, &f.root.join("sealed-order"), &|| Ok(()), |ordered| {
                PermissionBatch::build(domain, Some(ordered), vec![request(120), request(320)], &|| Ok(()))
            })
        }).unwrap();
        let file = format!("images/{}.png", "a".repeat(64));
        let capture = |n, t| serde_json::json!({"id":frame(n,t).id,"capture_source":"ordinary",
            "source_t_us":t,"recv_t_us":t+1,"source_uncertainty_us":0});
        let still = serde_json::json!({"seq":1,"recv_t_us":401,"kind":"still","admission_epoch":1,"file":file,
            "frame":capture(1,120),"seen_frame":capture(2,320),"seen_outcome":{"kind":"saved"}});
        sealed.check().unwrap();
        super::super::repair::fixture_install_withdrawal(&f.root, summary, &batch, &accepted, still);
        sealed.check().unwrap();
        // An append after seal invalidates the proof checked before the final
        // repair receipt, even though installation itself already succeeded.
        late.append(QpcTick(510), Source::Transition { foreground: true, prohibited: None,
            source_tick: None, anchor: None, bounds: Some((QpcTick(310), QpcTick(310))) });
        assert!(sealed.check().is_err());
        println!("PERF_LAST phase=withdrawal_fifo pressure={pressure} inventory={inventory} prefix={prefix} direct={} sealed_before=false sealed_seen=true", accepted.contains(target));
    }
}

#[test]
fn late_png_correction_agrees_with_the_sealed_capture_decision() {
    use crate::package::revocation::history::{Permission, PermissionBatch};
    for (event, at, survives) in [(10,20,true), (110,120,false)] {
        let mut history = cache::History::default();
        let mut f = Fixture::new();
        f.read(0,0,true);
        f.read(100,100,true);
        let file = format!("raw/images/{:064x}.png", 1);
        fs::create_dir(f.root.join("raw/images")).unwrap();
        fs::write(f.root.join(&file), b"picture").unwrap();
        append_png_provenance(&f, png_occurrence(1, &file, at));
        let mut progress = ImageProgress::default();
        f.correct_images(&mut progress, 1).unwrap();
        assert!(f.root.join(&file).is_file());

        f.event(event,200);
        f.read(210,210,false);
        f.read(300,300,true);
        f.advance(&mut history, &f.handle.snapshot(false).unwrap()).unwrap();
        f.correct_images(&mut progress, 1).unwrap();
        f.read(400,400,true);
        f.correct_images(&mut progress, 1).unwrap();
        let exists = f.root.join(&file).try_exists().unwrap();
        assert!(exists, "the withdrawal pass only corrects journal references");
        assert_eq!(f.delivered(frame(1,at).id), !survives);

        let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary,
            span: Span::new(SessionTimeUs(0), SessionTimeUs(500)).unwrap() };
        let request = Permission::Capture(Bounds::new(SessionTimeUs(at), SessionTimeUs(at)).unwrap());
        let sealed = f.journal.take().unwrap().seal().unwrap();
        let reference = sealed.with_source(f.receipt.clock, &f.root.join("sealed-source"), &|| Ok(()), |source| {
            source.with_resolved(1, &f.root.join("sealed-order"), &|| Ok(()), |ordered| {
                PermissionBatch::build(domain, Some(ordered), vec![request], &|| Ok(()))?
                    .permits(1, domain.source, request)
            })
        }).unwrap();
        assert_eq!(survives, reference);
    }
}

#[test]
fn accepted_png_is_revisited_by_actual_late_epoch_dispatch() {
    let mut history = cache::History::default();
    let f = Fixture::new(); f.read(0,0,true); f.read(100,100,true);
    let file = format!("raw/images/{}.png","a".repeat(64));
    fs::create_dir(f.root.join("raw/images")).unwrap(); fs::write(f.root.join(&file),b"fixture").unwrap();
    append_png_provenance(&f,png_occurrence(1,&file,150));
    let earlier = format!("raw/images/{}.png", "b".repeat(64));
    fs::write(f.root.join(&earlier), b"earlier").unwrap();
    append_png_provenance(&f,png_occurrence(2,&earlier,50));
    let mut progress = ImageProgress::default();
    f.correct_images(&mut progress,2).unwrap();
    assert!(f.root.join(&file).exists()); assert!(!f.delivered(frame(1,150).id));
    // Settle any revision generated by initial artifact construction first.
    f.correct_images(&mut progress,2).unwrap();
    assert!(!f.handle.images_dirty(&progress));
    f.event(120,200); f.read(210,210,false);
    let snapshot = f.handle.snapshot(false).unwrap(); f.advance(&mut history, &snapshot).unwrap();
    assert!(f.handle.images_dirty(&progress),"adopted history must wake the PNG owner to reconsider published occurrences");
    f.correct_images(&mut progress,2).unwrap();
    assert!(f.delivered(frame(1,150).id));
    assert!(f.root.join(file).exists());
    assert_eq!(fs::read(f.root.join(earlier)).unwrap(), b"earlier");
    assert!(!f.delivered(frame(2,50).id));
}
#[test]
fn segment_waits_for_its_epoch_before_checking_capture_time() {
    let f = Fixture::new();
    let _disk = HealthyDisk::start(&f);
    f.read(0, 0, true);
    f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(SessionTimeUs(100))).unwrap_or_else(|e| panic!("{e}"));
    let opening = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(100), time: SessionTimeUs(100) };
    let (mut summary, mut row, media) = handoff_fixture(&f, MonitorId(1), SegmentId(1));
    summary.encoding.as_mut().unwrap().admission_epoch = opening.epoch;
    row.admission_epoch = opening.epoch;
    row.source_t_us = Some(SessionTimeUs(i64::MAX - 1));
    row.source_uncertainty_us = None;
    f.handle.register_video(&summary, &[row], 0).unwrap_or_else(|e| panic!("{e}"));
    let mut progress = bundles::Progress::default();
    let snapshot = f.handle.snapshot(false).unwrap();
    let wait = f.process(&snapshot, &mut progress).unwrap();
    assert_eq!(wait, WaitFor::epoch());
    drop(snapshot);
    f.handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
    assert!(f.with_epochs(|epochs| progress.needs_service(epochs)));
    let snapshot = f.handle.snapshot(false).unwrap();
    let wait = f.process(&snapshot, &mut progress).unwrap();
    assert!(wait.epoch_registration);
    assert_eq!(wait.fence, Some(SessionTimeUs(i64::MAX)));
    drop(snapshot);
    let end = SessionTimeUs(i64::MAX - 1000);
    f.handle.fixture_epoch(opening, SelectedSourceKind::Ordinary, Some(end)).unwrap_or_else(|e| panic!("{e}"));
    assert!(f.with_epochs(|epochs| progress.needs_service(epochs)));
    let snapshot = f.handle.snapshot(false).unwrap();
    let wait = f.process(&snapshot, &mut progress).unwrap();
    assert_eq!(wait.fence, Some(end));
    assert!(!wait.epoch_registration);
    assert_eq!(fs::read(media).unwrap(), b"released");
}

#[test]
fn new_bundle_skips_old_pending_rows_for_increasing_histories() {
    for count in [10_u32,100,1000] {
        let f = Fixture::new();
        let _disk = HealthyDisk::start(&f);
        f.read(0,0,true);
        let mut progress = bundles::Progress::default();
        let register = |segment: u32| {
            let (summary, mut row, _) = handoff_fixture(&f, MonitorId(1), SegmentId(segment));
            row.source_t_us = Some(SessionTimeUs(i64::MAX-1));
            row.source_uncertainty_us = None;
            f.handle.register_video(&summary,&[row],0).unwrap_or_else(|e| panic!("{e}"));
        };
        let mut samples = Vec::with_capacity(count as usize);
        for segment in 1..=count {
            let started = Instant::now(); register(segment);
            samples.push(started.elapsed().as_micros());
        }
        performance_samples("bundle_register_metadata", count as usize, &mut samples);
        let started = Instant::now();
        let snapshot = f.handle.snapshot(false).unwrap();
        assert!(f.process(&snapshot,&mut progress).unwrap().pending());
        performance_samples("bundle_initial_pending", count as usize, &mut [started.elapsed().as_micros()]);
        let before = progress.pending_rows;
        let started = Instant::now();
        register(count+1);
        let snapshot = f.handle.snapshot(false).unwrap();
        assert!(f.process(&snapshot,&mut progress).unwrap().pending());
        performance_samples("bundle_append_pending", count as usize, &mut [started.elapsed().as_micros()]);
        eprintln!("PERF history={count} pending_rows_before={before} pending_rows_after={}", progress.pending_rows);
        assert_eq!(progress.pending_rows,before,"new registration must not read old time-pending candidates");
        let first = crate::package::ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(1) };
        assert_eq!(fs::read(f.root.join(first.relative_uri())).unwrap(), b"released");
    }
}

// Wall-clock samples are separate from synthetic evidence timestamps. Each phase measures only the work between its timestamps.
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
#[ignore = "manual evidence history performance matrix; enable -Stress"]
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
    crate::package::revocation::journal::report_raw_layout();
    eprintln!("PERF history_diagnostics dev_log={} sink={} counters={}", cfg!(feature = "dev-log"),
        if cfg!(feature = "dev-log") { "fixture_file" } else { "disabled" },
        if cfg!(feature = "dev-log") { "owner_timing" } else { "NA" });
    for size in [10_usize, 100, 1000, 5000] {
        let mut history = cache::History::default();
        let mut f = Fixture::new();
        let _disk = HealthyDisk::start(&f);
        let started = Instant::now();
        // A single burst, without prefix requests from the feed. Cold
        // adoption takes the first snapshot. Capacity is tested separately
        // with JournalGroup held before its first service.
        let evidence = &f.handle.0.evidence;
        for i in 0..size {
            let at = (i as i64) * 100;
            f.read(at, at, true);
            let invalid = evidence.failed();
            if invalid {
                eprintln!("PERF_LAST phase=history_feed history={size} expected_invalid=false actual_invalid={invalid} index={i} burst={size} reason=evidence_invalid");
            }
            assert!(!invalid, "history={size} evidence invalid after read {i}, burst={size}");
        }
        let feed = started.elapsed();
        eprintln!("PERF history={size} burst={size} intermediate_prefixes=0 prefix_wait_us=NA");
        performance_samples("feed", size, &mut [feed.as_micros()]);
        let adopt = |history: &mut cache::History| {
            let snapshot = f.handle.snapshot(false)
                .unwrap_or_else(|e| panic!("history={size} snapshot failed, evidence_failed={}: {e}", evidence.failed()));
            f.advance(history, &snapshot).unwrap_or_else(|e| panic!(
                "history={size} advance failed, rows={}: {e}", snapshot.prefix.readable_prefix().rows));
        };
        let started = Instant::now();
        adopt(&mut history);
        performance_samples("cold_adoption", size, &mut [started.elapsed().as_micros()]);
        assert_eq!(history.normalized(), size as u64);
        let recorder = f.journal.as_ref().unwrap().recorder();
        let flush_warm = recorder.snapshot_counts();
        let mut samples = Vec::with_capacity(1000);
        for seq in 2..1002 {
            let started = Instant::now();
            assert_eq!(super::super::video::fixture_source_permission(&f.policy, &frame(seq, 10)).unwrap(), Some(true));
            samples.push(started.elapsed().as_micros());
        }
        performance_samples("warm_video_permission", size, &mut samples);
        assert_eq!(recorder.snapshot_counts(), flush_warm);
        samples.clear();
        for _ in 0..1000 {
            let started = Instant::now();
            adopt(&mut history);
            samples.push(started.elapsed().as_micros());
        }
        performance_samples("warm_adoption", size, &mut samples);
        assert_eq!(history.normalized(), size as u64);
        let tail = (size as i64) * 100;
        let started = Instant::now();
        f.read(tail, tail, true);
        adopt(&mut history);
        performance_samples("append_one_and_adopt", size, &mut [started.elapsed().as_micros()]);
        assert_eq!(history.normalized(), size as u64 + 1);
        let started = Instant::now();
        f.event(tail + 20, tail + 100);
        f.read(tail + 110, tail + 110, false);
        adopt(&mut history);
        for (seq, at, allowed) in [(1003, tail + 50, false), (1004, 10, true)] {
            assert_eq!(super::super::video::fixture_source_permission(&f.policy, &frame(seq, at)).unwrap(), Some(allowed));
        }
        performance_samples("late_invalidation", size, &mut [started.elapsed().as_micros()]);
        let end = SessionTimeUs(tail + 200);
        f.handle.fixture_epoch(f.receipt.boundary, SelectedSourceKind::Ordinary, Some(end)).unwrap_or_else(|e| panic!("{e}"));
        let started = Instant::now();
        let snapshot = f.handle.snapshot(false).unwrap();
        f.advance(&mut history, &snapshot).unwrap();
        let report_started = Instant::now();
        eprintln!("PERF_LAST phase=before_evidence_seal history={size}");
        let report_time = report_started.elapsed();
        let seal = f.journal.take().unwrap().seal().unwrap_or_else(|error| {
            eprintln!("PERF_LAST phase=history_seal history={size} expected=sealed actual=error prefix_rows={} reason=seal_failed", snapshot.prefix.readable_prefix().rows);
            panic!("{error:?}")
        });
        #[cfg(feature = "dev-log")]
        super::super::video_diagnostics::fixture_begin();
        let normalized = seal.normalize(f.receipt.clock, &f.root.join("perf-reference.jsonl"), || Ok(())).unwrap();
        let source = normalized.sources_checked(&f.root.join("perf-source"), &|| Ok(())).unwrap();
        let ordered = source.resolve_checked(1, &f.root.join("perf-ordered"), &|| Ok(())).unwrap();
        let span = Span::new(SessionTimeUs(0), end).unwrap();
        snapshot.prefix.with_source(snapshot.clock, &f.root.join("live-source"), &|| snapshot.check(), |source| {
            source.with_resolved(1, &f.root.join("live-ordered"), &|| snapshot.check(), |current| {
                let same = current.same_allowed(&ordered, 1, span, |_| {}, &|| snapshot.check())?;
                if !same {
                    eprintln!("PERF_LAST phase=order_reference history={size} expected=true actual={same} sealed={} prefix={}",
                        seal.revision(), snapshot.prefix.revision());
                }
                assert!(same);
                Ok(())
            })
        }).unwrap();
        assert!(!f.handle.0.root.join("history-cache").try_exists().unwrap());
        performance_samples("full_reference_check", size, &mut [started.elapsed().saturating_sub(report_time).as_micros()]);
        #[cfg(feature = "dev-log")]
        let _ = super::super::video_diagnostics::fixture_end("history", size, 0);
        eprintln!("PERF history={size} before_seal_report_us={}", report_time.as_micros());
        eprintln!("PERF_HISTORY_SEAL history={size} revision={} bytes={} prefix_rows={} prefix_bytes={}",
            seal.revision(), fs::metadata(f.root.join("raw/evidence.jsonl")).unwrap().len(),
            snapshot.prefix.readable_prefix().rows, snapshot.prefix.readable_prefix().bytes);
    }
}

#[test]
fn png_bounded_group_includes_proof_beyond_current_occurrence_cursor() {
    use std::io::Write;
    let f = Fixture::new(); f.read(0, 0, true);
    let count = crate::package::revocation::journal::CHUNK_RECORDS as u64;
    let file = format!("raw/images/{:064x}.png", 1);
    fs::create_dir(f.root.join("raw/images")).unwrap();
    fs::write(f.root.join(&file), b"shared").unwrap();
    let mut journal = fs::File::create(f.root.join("raw/image_provenance.jsonl")).unwrap();
    writeln!(journal, "{}", png_occurrence(1, &file, 50)).unwrap();
    for seq in 2..=count {
        let name = format!("raw/images/{seq:064x}.png");
        writeln!(journal, "{}", serde_json::json!({"seq":seq,"file":name,"capture_source":"elevated","published":false})).unwrap();
    }
    writeln!(journal, "{}", serde_json::json!({"seq":count+1,"file":file,"capture_source":"elevated","published":true})).unwrap();
    drop(journal);
    let mut progress = ImageProgress::default();
    progress.fixture_connect(&f.handle);
    f.handle.withdraw_capture(frame(1, 50).id, SessionTimeUs(50)).unwrap();
    f.correct_images(&mut progress, count+1).unwrap();
    assert!(f.root.join(&file).is_file());
    assert_eq!(progress.sequence(), count+1);
    assert!(!f.handle.0.root.join("touched-png").exists());
}

#[cfg(feature = "dev-log")]
#[path = "tests/performance.rs"]
mod performance;

#[test]
fn r17_prefix_live_stop_with_stalled_writer() {
    use crate::package::journal::JournalGroup;
    use super::super::pipeline::{Pipeline, Wake};
    for png in [true, false] {
        let f = Fixture::new();
        let worker = &f.handle.0.worker;
        worker.connect_fixture_pipeline(Arc::new(Pipeline::new(std::iter::once(MonitorId(1)))));
        let mut group = JournalGroup::default();
        let journal = Journal::<Raw>::in_group(&mut group, f.root.join("raw/stalled.jsonl"), |_| {});
        let root = f.root.join("stalled");
        fs::create_dir(&root).unwrap();
        let live = Handle::fixture_create(&root, worker, journal.recorder()).unwrap();
        let mut progress = ImageProgress::default();
        if png {
            let wake = Arc::new(Wake::default());
            worker.pipeline_notify().connect_png(&wake);
            progress.connect(&live, wake).unwrap();
        } else {
            worker.pipeline_notify().connect_repair(&live.0.wake);
        }
        worker.fixture_repair_handoff();
        group.wake.bind();
        group.wake.take();
        let (done, result) = std::sync::mpsc::sync_channel(1);
        thread::scope(|scope| {
            scope.spawn(move || {
                let outcome = live.snapshot(png).map(|p| p.prefix.revision()).map_err(|e| e.kind());
                done.send(outcome).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !group.wake.take() && Instant::now() < deadline { group.wake.wait(Some(deadline)); }
            let before = result.recv_timeout(Duration::from_millis(40));
            let stop = Instant::now();
            worker.request_stop();
            let stopped = result.recv_timeout(if png { Duration::from_secs(1) } else { Duration::from_millis(40) });
            let elapsed = stop.elapsed();
            // No writer service until after the Stop observation.
            let _ = group.service();
            assert!(matches!(before, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            if png {
                assert_eq!(stopped.unwrap(), Err(io::ErrorKind::Interrupted));
            } else {
                assert!(matches!(stopped, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
                assert_eq!(result.recv_timeout(Duration::from_secs(1)).unwrap(), Ok(0));
            }
            eprintln!("PERF_LAST phase=prefix_stop png={png} completed_before_writer={png} observation_us={}", elapsed.as_micros());
        });
        drop(journal);
        group.finish();
    }
}
