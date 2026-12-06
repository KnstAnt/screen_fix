//! Authored golden/count/failure fixtures. Execution requires authorization.
use super::*;
use crate::package::revocation::{raw::{Capture, Read, Source}, timeline::{Bounds, Span}};
use crate::protocol::{QpcFrequency, QpcTick};
use std::num::NonZeroU64;

struct Fixture { directory: PathBuf, journal: Option<Owner<Raw>>, capture: Capture, store: Store }
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("screen-fix-incremental-{}-{nonce}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&directory).unwrap();
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        let journal = Owner::<Raw>::start(directory.join("native.jsonl"), |_| {}).unwrap();
        let capture = Capture { clock, recorder: journal.recorder() };
        let store = Store::create(&directory.join("history"), clock).unwrap();
        Self { directory, journal: Some(journal), capture, store }
    }
    fn read(&self, epoch: u64, before: i64, after: i64, since: Option<i64>) {
        self.capture.append(QpcTick(after), Source::Snapshot { read: Read { clock: self.capture.clock, before: QpcTick(before), after: QpcTick(after) },
            admission: epoch, permission: since.map(|since| Bounds::new(SessionTimeUs(since), SessionTimeUs(after)).unwrap()), generation: since.map(|_| 1) });
    }
    fn event(&self, source: i64, receipt: i64) {
        self.capture.append(QpcTick(receipt), Source::Transition { foreground: true, source_tick: None, anchor: None,
            bounds: Some((QpcTick(source), QpcTick(source))) });
    }
    fn advance(&mut self) {
        let prefix = self.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
        self.store.advance(&prefix, &|from, to| fs::rename(from, to), &|| Ok(())).unwrap();
    }
    fn prepare(&mut self, epoch: u64, old: Option<&Prepared>, name: &str) -> Option<Prepared> {
        self.store.prepare_epoch(epoch, old, &self.directory.join(name), &|| Ok(())).unwrap()
    }
    fn compare(&self, prepared: &Prepared, name: &str) {
        let prefix = self.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
        let normalized = prefix.normalize(self.capture.clock, &self.directory.join(format!("{name}-normalized")), || Ok(())).unwrap();
        let source = normalized.sources_checked(&self.directory.join(format!("{name}-sources")), &|| Ok(())).unwrap();
        let reference = source.resolve_checked(prepared.epoch, &self.directory.join(format!("{name}-reference")), &|| Ok(())).unwrap();
        let domain = Span::new(SessionTimeUs(0), SessionTimeUs(10_000)).unwrap();
        let mut actual = prepared.ordered.build_index_checked(prepared.epoch, domain, &self.directory.join(format!("{name}-actual.idx")), &|| Ok(())).unwrap();
        let mut expected = reference.build_index_checked(prepared.epoch, domain, &self.directory.join(format!("{name}-expected.idx")), &|| Ok(())).unwrap();
        assert!(actual.same_runs(&mut expected, &|| Ok(())).unwrap());
    }
}
impl Drop for Fixture {
    fn drop(&mut self) { if let Some(owner) = self.journal.take() { let _ = owner.seal(); } let _ = fs::remove_dir_all(&self.directory); }
}

#[test]
fn exact_delta_cursor_keeps_other_admission_and_unchanged_wakes_out_of_replay() {
    let mut f = Fixture::new();
    f.read(1, 0, 0, Some(0)); f.advance();
    let first = f.prepare(1, None, "first").unwrap();
    let before = f.store.operations();
    f.advance();
    assert!(f.prepare(1, Some(&first), "unchanged").is_none());
    assert!(!f.directory.join("unchanged").exists());
    assert_eq!(f.store.operations().normalized, before.normalized);
    assert_eq!(f.store.operations().replayed, before.replayed);
    f.read(2, 20, 20, Some(20)); f.advance();
    assert_eq!(f.store.operations().normalized, before.normalized + 1);
    assert!(f.prepare(1, Some(&first), "other-epoch").is_none());
    assert_eq!(f.store.operations().replayed, before.replayed);
    let other = f.prepare(2, None, "epoch2").unwrap();
    assert_eq!(other.projected_count, 1);
    f.compare(&other, "epoch2-golden");
}

#[test]
fn late_a_b_a_and_second_update_match_complete_source_order() {
    let mut f = Fixture::new();
    f.read(1, 0, 0, Some(0)); f.read(1, 50, 50, Some(0)); f.advance();
    let first = f.prepare(1, None, "first").unwrap();
    f.event(20, 100); f.event(40, 100); f.advance();
    let second = f.prepare(1, Some(&first), "second").unwrap();
    f.compare(&second, "late-aba");
    f.event(30, 120); f.read(1, 35, 35, None); f.advance();
    let third = f.prepare(1, Some(&second), "third").unwrap();
    f.compare(&third, "second-correction");
    let before = f.store.operations();
    assert!(f.prepare(1, Some(&third), "same").is_none());
    assert_eq!(f.store.operations().resolved_sorted, before.resolved_sorted);
}

#[test]
fn eof_claim_is_not_checkpointed_and_older_pending_emission_rolls_back() {
    let mut f = Fixture::new();
    f.read(1, 0, 0, Some(0)); f.event(20, 20);
    for i in 0..CHUNK_RECORDS { f.read(1, 1_000 + i as i64, 5_000, Some(0)); }
    f.advance();
    let first = f.prepare(1, None, "first").unwrap();
    let old_replayed = f.store.operations().replayed;
    let mut index = first.ordered.build_index_checked(1, Span::new(SessionTimeUs(0), SessionTimeUs(10_000)).unwrap(),
        &f.directory.join("before.idx"), &|| Ok(())).unwrap();
    assert!(index.permits_capture(Bounds::new(SessionTimeUs(30), SessionTimeUs(30)).unwrap()).unwrap());
    f.event(3_000, 6_000); f.advance();
    let before_rollback = f.store.operations();
    let second = f.prepare(1, Some(&first), "second").unwrap();
    let after_rollback = f.store.operations();
    assert_eq!(after_rollback.normalized_discovery_read - before_rollback.normalized_discovery_read, 1);
    assert_eq!(after_rollback.old_resolved_read - before_rollback.old_resolved_read, first.resolved_count * 2,
        "both old sorted streams are read even when the EOF/suffix rows are discarded");
    let mut points = Checkpoints::open(&first.directory.join("checkpoints")).unwrap();
    let retained = points.before((SessionTimeUs(3_000), SessionTimeUs(3_000), second.revision)).unwrap().1;
    assert!(after_rollback.old_resolved_read - before_rollback.old_resolved_read > retained.emitted * 2);
    assert_eq!(after_rollback.resolved_merge_inputs - before_rollback.resolved_merge_inputs, second.resolved_count * 2);
    assert_eq!(after_rollback.old_dependency_read - before_rollback.old_dependency_read, 1,
        "the discarded provisional EOF dependency was read and is counted");
    assert!(f.store.operations().replayed - old_replayed <= CHUNK_RECORDS as u64);
    f.compare(&second, "eof-rollback");
    let mut index = second.ordered.build_index_checked(1, Span::new(SessionTimeUs(0), SessionTimeUs(10_000)).unwrap(),
        &f.directory.join("after.idx"), &|| Ok(())).unwrap();
    assert!(!index.permits_capture(Bounds::new(SessionTimeUs(30), SessionTimeUs(30)).unwrap()).unwrap());
    let mut footprints = BufReader::new(File::open(second.directory.join("dependencies.jsonl")).unwrap());
    while let Some(row) = read_dependency(&mut footprints, &|| Ok(())).unwrap() {
        assert_ne!(row.inference.original_revision, 2, "invalid earlier EOF inference cannot survive the checkpoint");
    }
}

#[test]
fn pending_old_transition_can_sort_before_retained_output_after_append() {
    let mut f = Fixture::new();
    f.read(1, 0, 0, Some(0)); f.event(20, 20);
    for i in 0..CHUNK_RECORDS { f.read(1, 30 + i as i64, 30 + i as i64, Some(0)); }
    f.advance(); let first = f.prepare(1, None, "first").unwrap();
    f.event(2_000, 2_000); f.read(1, 2_001, 2_001, Some(0)); f.advance();
    let second = f.prepare(1, Some(&first), "second").unwrap();
    f.compare(&second, "old-emission");
    let mut rows = Records::<Resolved>::open(&second.ordered.starts).unwrap();
    let records = rows.by_ref().collect::<Vec<_>>(); rows.check().unwrap();
    assert_eq!(records.iter().filter(|row| row.evidence.revision == 2 && row.evidence.settled_by.is_none()).count(), 1);
    assert!(records.windows(2).all(|pair| key(&pair[0], false) <= key(&pair[1], false)));
}

#[test]
fn immutable_run_compaction_preserves_count_and_reclaims_replaced_runs() {
    let mut f = Fixture::new();
    for i in 0..MERGE_FAN_IN {
        f.read(1, i as i64, i as i64, Some(0)); f.advance();
    }
    let state = f.store.partition("epoch-1").unwrap();
    assert_eq!(state.count, MERGE_FAN_IN);
    assert_eq!(state.runs.len(), 1);
    assert_eq!(state.runs[0].level, 1);
    assert_eq!(f.store.operations().normalized, MERGE_FAN_IN);
    assert_eq!(f.store.operations().source_merged, MERGE_FAN_IN);
    assert!(!f.store.directory.join("transactions/1/epoch-1/source-0-0.jsonl").exists());
    let prepared = f.prepare(1, None, "after-merge").unwrap();
    f.compare(&prepared, "compacted");
}

#[test]
fn failed_root_publication_cannot_adopt_prepared_partitions_or_retry() {
    let mut f = Fixture::new();
    f.read(1, 0, 0, Some(0)); f.read(2, 10, 10, Some(10));
    let prefix = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let error = f.store.advance(&prefix, &|_, _| Err(technical_error(io::ErrorKind::PermissionDenied, "injected publication failure")), &|| Ok(())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    let root: Root = json(&f.store.directory.join("ROOT.json")).unwrap();
    assert_eq!(root.revision, 0); assert_eq!(root.raw_offset, 0);
    assert_eq!(f.store.revision(), 0);
    assert!(f.store.prepare_epoch(1, None, &f.directory.join("forbidden"), &|| Ok(())).is_err());
    assert!(!f.directory.join("forbidden").exists());
    assert!(f.store.advance(&prefix, &|from, to| fs::rename(from, to), &|| Ok(())).is_err());
}

#[test]
fn checkpoint_corruption_fails_closed() {
    let mut f = Fixture::new();
    for i in 0..CHUNK_RECORDS { f.read(1, i as i64, i as i64, Some(0)); }
    f.advance(); let first = f.prepare(1, None, "first").unwrap();
    let mut points = Checkpoints::open(&first.directory.join("checkpoints")).unwrap();
    let point = points.at(0).unwrap();
    let file = f.store.directory.join("epochs/1/states").join(point.state.to_string());
    fs::write(file, b"corrupt checkpoint").unwrap();
    f.read(1, 2_000, 2_000, Some(0)); f.advance();
    assert!(f.store.prepare_epoch(1, Some(&first), &f.directory.join("bad"), &|| Ok(())).is_err());
    assert!(f.store.check().is_err());
}

#[test]
fn invalid_other_admission_record_is_rejected_before_projection() {
    let mut f = Fixture::new();
    let raw = Raw { envelope: Evidence { revision: 1, scope: Scope::Attempt,
        bounds: Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap(), received: SessionTimeUs(0),
        eligibility: super::super::super::timeline::Eligibility::Unknown, settled_by: None },
        staging_clock: f.capture.clock, received: QpcTick(0),
        source: Source::Snapshot { read: Read { clock: f.capture.clock, before: QpcTick(0), after: QpcTick(0) },
            admission: 0, permission: None, generation: None } };
    let path = f.directory.join("invalid.jsonl");
    let mut file = File::create_new(&path).unwrap(); write_row(&mut file, &raw).unwrap(); file.sync_all().unwrap(); drop(file);
    let prefix = Provisional { records: Sealed { path, revision: 1, failed: Arc::new(AtomicBool::new(false)), _record: PhantomData } };
    assert!(f.store.advance(&prefix, &|from, to| fs::rename(from, to), &|| Ok(())).is_err());
    assert_eq!(f.store.revision(), 0);
    assert_eq!(f.store.operations().normalized, 0);
}

#[test]
fn accepted_cursor_cannot_switch_journal_identity_even_at_equal_revision() {
    let mut f = Fixture::new(); f.read(1, 0, 0, Some(0)); f.advance();
    let original = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let path = f.directory.join("different-native.jsonl");
    fs::copy(&original.records.path, &path).unwrap();
    let other = Provisional { records: Sealed { path, revision: original.records.revision,
        failed: Arc::new(AtomicBool::new(false)), _record: PhantomData } };
    assert!(f.store.advance(&other, &|from, to| fs::rename(from, to), &|| Ok(())).is_err());
    assert!(!f.capture.recorder.failed(), "metadata identity failure must not rewrite authoritative raw health");
    assert!(f.store.check().is_err());
}

#[test]
fn loss_barrier_and_before_epoch_attempt_evidence_keep_complete_projection_context() {
    let mut f = Fixture::new();
    f.event(10, 10); f.read(2, 20, 20, Some(20)); f.advance();
    let first = f.prepare(2, None, "leading").unwrap();
    assert_eq!(first.projected_count, 2);
    f.compare(&first, "leading-reference");
    f.capture.append(QpcTick(50), Source::Loss { first: QpcTick(30), count: 2 });
    f.read(2, 60, 60, Some(60)); f.advance();
    let second = f.prepare(2, Some(&first), "loss").unwrap();
    f.compare(&second, "loss-reference");
}

#[test]
fn truncated_raw_prefix_and_nonconsecutive_revision_cannot_commit() {
    for skipped in [false, true] {
        let mut f = Fixture::new();
        let raw = Raw { envelope: Evidence { revision: if skipped { 2 } else { 1 }, scope: Scope::Attempt,
            bounds: Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap(), received: SessionTimeUs(0),
            eligibility: super::super::super::timeline::Eligibility::Unknown, settled_by: None },
            staging_clock: f.capture.clock, received: QpcTick(0), source: Source::Barrier };
        let path = f.directory.join("incomplete.jsonl");
        let mut file = File::create_new(&path).unwrap(); write_row(&mut file, &raw).unwrap(); file.sync_all().unwrap(); drop(file);
        let prefix = Provisional { records: Sealed { path, revision: 2, failed: Arc::new(AtomicBool::new(false)), _record: PhantomData } };
        assert!(f.store.advance(&prefix, &|from, to| fs::rename(from, to), &|| Ok(())).is_err());
        assert_eq!(f.store.revision(), 0);
        let root: Root = json(&f.store.directory.join("ROOT.json")).unwrap();
        assert_eq!(root.revision, 0);
    }
}

#[test]
fn known_prepublication_stop_keeps_raw_healthy_and_defers_private_cleanup() {
    let mut f = Fixture::new(); f.read(1, 0, 0, Some(0));
    let prefix = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let polls = std::cell::Cell::new(0_u32);
    let stopped = || {
        polls.set(polls.get() + 1);
        if polls.get() == 5 { Err(technical_error(io::ErrorKind::Interrupted, "transfer metadata at Stop")) } else { Ok(()) }
    };
    assert_eq!(f.store.advance(&prefix, &|from, to| fs::rename(from, to), &stopped).unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(f.store.revision(), 0);
    assert!(!f.capture.recorder.failed()); assert!(f.store.check().is_ok());
    assert!(f.store.abandoned.is_some());
    let first_transaction = f.store.next_transaction;
    f.store.advance(&prefix, &|from, to| fs::rename(from, to), &|| Ok(())).unwrap();
    assert!(f.store.root.transaction > first_transaction);
    assert!(f.store.abandoned.is_none());
    let prepared = f.prepare(1, None, "after-stop-transfer").unwrap();
    f.compare(&prepared, "transferred-reference");
}

#[test]
fn committed_root_survives_stop_during_retired_metadata_cleanup() {
    let mut f = Fixture::new();
    for i in 0..MERGE_FAN_IN - 1 { f.read(1, i as i64, i as i64, Some(0)); f.advance(); }
    f.read(1, 20, 20, Some(0));
    let prefix = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let committed = std::cell::Cell::new(false);
    let error = f.store.advance(&prefix, &|from, to| { fs::rename(from, to)?; committed.set(true); Ok(()) },
        &|| if committed.get() { Err(technical_error(io::ErrorKind::Interrupted, "Stop after durable metadata commit")) } else { Ok(()) }).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(f.store.revision(), MERGE_FAN_IN);
    assert!(f.store.check().is_ok()); assert!(f.store.abandoned.is_none());
    assert!(!f.capture.recorder.failed());
    let prepared = f.prepare(1, None, "committed-before-stop").unwrap();
    f.compare(&prepared, "committed-stop-reference");
}

#[test]
fn uncertain_publication_interruption_is_a_failure_even_if_root_move_succeeded() {
    let mut f = Fixture::new(); f.read(1, 0, 0, Some(0));
    let prefix = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let error = f.store.advance(&prefix, &|from, to| {
        fs::rename(from, to)?;
        Err(technical_error(io::ErrorKind::Interrupted, "unknown publication outcome"))
    }, &|| Ok(())).unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::Interrupted, "Stop handling cannot swallow uncertain publication");
    assert_eq!(f.store.revision(), 1, "readable committed identity is retained despite the failure");
    assert!(f.store.check().is_err()); assert!(f.store.abandoned.is_none());
    assert!(!f.capture.recorder.failed());
}

#[test]
fn buffered_partition_switch_and_interrupted_tail_match_complete_reference() {
    let mut f = Fixture::new();
    for i in 0..200 {
        let at = i * 10;
        f.read(if i % 2 == 0 { 1 } else { 2 }, at, at, Some(at));
        if i % 7 == 0 { f.event(at + 1, at + 2); }
    }
    let prefix = f.journal.as_ref().unwrap().snapshot(&|| Ok(())).unwrap();
    let normalized = f.store.directory.join("normalized.jsonl");
    let result = f.store.advance(&prefix, &|from, to| fs::rename(from, to), &|| {
        if fs::metadata(&normalized)?.len() > 0 { Err(io::Error::from(io::ErrorKind::Interrupted)) }
        else { Ok(()) }
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(f.store.root.revision, 0, "partial buffers cannot publish ROOT");
    f.advance();
    assert_eq!(f.store.root.revision, prefix.records.revision);
    for epoch in [1, 2] {
        let prepared = f.prepare(epoch, None, &format!("buffered-{epoch}")).unwrap();
        f.compare(&prepared, &format!("buffered-reference-{epoch}"));
    }
}
