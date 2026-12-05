use super::*;
use super::super::timeline::{Bounds, Eligibility, Scope};
use std::sync::atomic::AtomicU64;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-evidence-{}-{nonce}-{}",
            std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&path).unwrap(); Self(path)
    }
    fn path(&self, name: &str) -> PathBuf { self.0.join(name) }
}
impl Drop for Directory { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
fn event(revision: u64, at: i64, eligibility: Eligibility) -> Evidence {
    Evidence { revision, scope: Scope::Admission(1), bounds: Bounds::new(SessionTimeUs(at), SessionTimeUs(at)).unwrap(),
        received: SessionTimeUs(100), eligibility, settled_by: None }
}
fn span(start: i64, end: i64) -> Span { Span::new(SessionTimeUs(start), SessionTimeUs(end)).unwrap() }
fn fixture(dir: &Directory, records: &[Evidence], revision: u64) -> Sealed {
    let path = dir.path("evidence.jsonl");
    let mut writer = BufWriter::new(File::create_new(&path).unwrap());
    for event in records { write_row(&mut writer, event).unwrap(); }
    writer.flush().unwrap();
    Sealed { path, revision, failed: Arc::new(AtomicBool::new(false)), _record: PhantomData }
}

#[test]
fn accepted_journal_keeps_source_order_distinct_from_receipt_order() {
    let dir = Directory::new();
    let owner = Owner::start(dir.path("evidence.jsonl"), |_| {}).unwrap();
    let recorder = owner.recorder();
    use Eligibility::*;
    for mut item in [event(0, 0, Allowed), event(0, 80, Allowed), event(0, 20, Forbidden), event(0, 40, Allowed)] {
        // Received chronology may differ across producer hand-offs. Original
        // receipt remains intact; only the journal envelope is monotonic.
        item.received = SessionTimeUs(100 - item.bounds.earliest.0);
        assert!(recorder.append(item));
    }
    let sealed = owner.seal().unwrap();
    let mut original = Records::<Evidence>::open(&sealed.path).unwrap();
    let original = original.by_ref().collect::<Vec<_>>();
    assert_eq!(original.iter().map(|e| e.revision).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(original.iter().map(|e| e.received.0).collect::<Vec<_>>(), vec![100, 20, 80, 60]);
    let ordered = sealed.order(&dir.path("ordered")).unwrap();
    let result = dir.path("allowed.jsonl");
    ordered.write_allowed(1, span(0, 100), &result).unwrap();
    let runs = fs::read_to_string(result).unwrap().lines().map(|line| serde_json::from_str::<Span>(line).unwrap()).collect::<Vec<_>>();
    assert_eq!(runs, vec![span(0, 20), span(40, 100)]);
    assert!(!recorder.append(event(0, 90, Forbidden)));
    assert!(ordered.write_allowed(1, span(0, 100), &dir.path("late.jsonl")).is_err());
    assert!(sealed.order(&dir.path("late-order")).is_err());
}

#[test]
fn native_journal_normalizes_from_raw_qpc_not_the_staging_envelope() {
    use super::super::raw::{Capture, Read, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let staging = ClockOrigin { origin_qpc: QpcTick(10), qpc_frequency: frequency };
    let session = ClockOrigin { origin_qpc: QpcTick(100), ..staging };
    let owner = Owner::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let capture = Capture { clock: staging, recorder: owner.recorder() };
    capture.append(QpcTick(100), Source::Snapshot { read: Read { clock: session, before: QpcTick(100), after: QpcTick(100) },
        admission: 1, permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap()), generation: Some(1) });
    capture.append(QpcTick(150), Source::Snapshot { read: Read { clock: session, before: QpcTick(149), after: QpcTick(150) },
        admission: 1, permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(50)).unwrap()), generation: Some(1) });
    // Both delayed callbacks follow the newer checked read. Their source
    // chronology survives even though their receipt chronology differs.
    for (lo, hi, receipt) in [(120, 122, 180), (140, 142, 175)] {
        capture.append(QpcTick(receipt), Source::Transition { foreground: true, source_tick: None,
            anchor: None, bounds: Some((QpcTick(lo), QpcTick(hi))) });
    }
    let sealed = owner.seal().unwrap();
    let normalized = sealed.normalize(session, &dir.path("normalized.jsonl"), || Ok(())).unwrap();
    let mut records = Records::<Observation>::open(&normalized.path).unwrap();
    let rows = records.by_ref().collect::<Vec<_>>(); records.check().unwrap();
    assert_eq!(rows.iter().map(|r| r.evidence.revision).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(rows[1].evidence.bounds, Bounds::new(SessionTimeUs(49), SessionTimeUs(50)).unwrap());
    assert_eq!(rows[2].evidence.bounds, Bounds::new(SessionTimeUs(20), SessionTimeUs(22)).unwrap());
    assert_eq!(rows[3].evidence.received, SessionTimeUs(75));
    let ordered = normalized.sources(&dir.path("source")).unwrap().resolve(1, &dir.path("resolved")).unwrap();
    let mut index = ordered.build_index(1, span(0, 100), &dir.path("allowed.idx")).unwrap();
    assert!(index.permits_capture(Bounds::new(SessionTimeUs(45), SessionTimeUs(46)).unwrap()).unwrap());
    assert!(!index.permits_capture(Bounds::new(SessionTimeUs(30), SessionTimeUs(31)).unwrap()).unwrap());
    assert!(sealed.normalize(ClockOrigin { origin_qpc: QpcTick(101), ..session }, &dir.path("wrong-clock.jsonl"), || Ok(())).is_err());
    assert!(!dir.path("wrong-clock.jsonl").exists());
    let checks = std::cell::Cell::new(0);
    assert!(sealed.normalize(session, &dir.path("interrupted.jsonl"), || {
        checks.set(checks.get() + 1);
        if checks.get() == 3 { Err(io::Error::other("injected shutdown deadline")) } else { Ok(()) }
    }).is_err());
    assert!(!dir.path("interrupted.jsonl").exists());
}

#[test]
fn external_merge_crosses_chunk_and_fan_in_boundaries() {
    let dir = Directory::new();
    let count = CHUNK_RECORDS * (MERGE_FAN_IN as usize + 1) + 1;
    let records = (0..count).map(|i| event(i as u64 + 1, (count - i) as i64, Eligibility::Allowed)).collect::<Vec<_>>();
    let sealed = fixture(&dir, &records, count as u64);
    let ordered = sealed.order(&dir.path("ordered")).unwrap();
    for path in [&ordered.starts, &ordered.ends] {
        let mut reader = Records::<Evidence>::open(path).unwrap();
        let sorted = reader.by_ref().collect::<Vec<_>>(); reader.check().unwrap();
        assert_eq!(sorted.len(), count);
        assert!(sorted.windows(2).all(|pair| pair[0].bounds.earliest < pair[1].bounds.earliest));
        assert_eq!(sorted.first().unwrap().revision, count as u64);
        assert_eq!(sorted.last().unwrap().revision, 1);
    }
}

#[test]
fn sealed_sequence_rejects_missing_duplicate_and_invalid_other_admission() {
    for (records, revision) in [
        (vec![event(1, 0, Eligibility::Allowed)], 2),
        (vec![event(1, 0, Eligibility::Allowed), event(1, 2, Eligibility::Forbidden)], 2),
        (vec![event(2, 0, Eligibility::Allowed)], 1),
        (vec![Evidence { scope: Scope::Admission(0), ..event(1, 0, Eligibility::Allowed) }], 1),
        (vec![Evidence { scope: Scope::Admission(2), bounds: Bounds { earliest: SessionTimeUs(2), latest: SessionTimeUs(1) },
            ..event(1, 0, Eligibility::Allowed) }], 1),
    ] {
        let dir = Directory::new();
        assert!(fixture(&dir, &records, revision).order(&dir.path("ordered")).is_err());
    }
}

#[test]
fn malformed_overlong_and_unterminated_records_are_not_eof() {
    for bytes in [b"not json\n".to_vec(), vec![b'x'; RECORD_BYTES as usize + 1],
        serde_json::to_vec(&event(1, 0, Eligibility::Allowed)).unwrap()] {
        let dir = Directory::new();
        let path = dir.path("bad.jsonl"); fs::write(&path, bytes).unwrap();
        let mut records = Records::<Evidence>::open(&path).unwrap();
        assert!(records.next().is_none()); assert!(records.check().is_err());
    }
}

#[test]
fn failed_output_never_becomes_an_accepted_allowed_file() {
    let dir = Directory::new();
    let ordered = fixture(&dir, &[event(1, 0, Eligibility::Allowed)], 1).order(&dir.path("ordered")).unwrap();
    let existing = dir.path("existing.jsonl"); fs::write(&existing, b"keep").unwrap();
    assert!(ordered.write_allowed(1, span(0, 100), &existing).is_err());
    assert_eq!(fs::read(&existing).unwrap(), b"keep");
    let incomplete = dir.path("incomplete.jsonl");
    assert!(ordered.write_allowed(1, Span { start: SessionTimeUs(2), end: SessionTimeUs(1) }, &incomplete).is_err());
    assert!(!incomplete.exists());
}

#[test]
fn delayed_global_notice_is_applied_to_the_original_time_not_the_current_epoch() {
    let dir = Directory::new();
    let global = |revision, at, eligibility| Evidence { scope: Scope::Attempt, ..event(revision, at, eligibility) };
    // The final receipt concerns epoch 1 although epoch 2 has already opened.
    let records = [event(1, 0, Eligibility::Allowed),
        Evidence { scope: Scope::Admission(2), ..event(2, 60, Eligibility::Allowed) },
        global(3, 20, Eligibility::Forbidden)];
    let ordered = fixture(&dir, &records, 3).order(&dir.path("ordered")).unwrap();
    for (admission, bounds, expected) in [(1, span(0, 40), vec![span(0, 20)]),
        (2, span(60, 100), vec![span(60, 100)])] {
        let output = dir.path(&format!("epoch-{admission}.jsonl"));
        ordered.write_allowed(admission, bounds, &output).unwrap();
        let actual = fs::read_to_string(output).unwrap().lines()
            .map(|line| serde_json::from_str::<Span>(line).unwrap()).collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
}

#[test]
fn sealed_disk_index_keeps_capture_and_display_checks_separate() {
    let dir = Directory::new();
    use Eligibility::*;
    let ordered = fixture(&dir, &[event(1, 0, Allowed), event(2, 20, Forbidden), event(3, 80, Allowed)], 3)
        .order(&dir.path("ordered")).unwrap();
    let path = dir.path("allowed.idx");
    drop(ordered.build_index(1, span(0, 100), &path).unwrap());
    let mut index = super::super::index::Index::open(&path, 3, 1).unwrap();
    assert_eq!(index.admission(), 1);
    for (lo, hi, allowed) in [(0, 0, true), (10, 19, true), (19, 20, false),
        (20, 20, false), (79, 80, false), (80, 99, true), (99, 100, false)] {
        assert_eq!(index.permits_capture(Bounds::new(SessionTimeUs(lo), SessionTimeUs(hi)).unwrap()).unwrap(), allowed);
    }
    let mut fragments = Vec::new();
    index.fragments(span(10, 90), |part| { fragments.push(part); Ok(()) }).unwrap();
    assert_eq!(fragments, vec![span(10, 20), span(80, 90)]);
    assert!(super::super::index::Index::open(&path, 2, 1).is_err());
    assert!(super::super::index::Index::open(&path, 3, 2).is_err());
    drop(index);
    File::options().write(true).open(&path).unwrap().set_len(33).unwrap();
    assert!(super::super::index::Index::open(&path, 3, 1).is_err());
}

#[test]
fn original_observations_and_derived_constraints_use_distinct_validation() {
    use super::super::reconcile::ObservationKind;
    let dir = Directory::new();
    let owner = Owner::<Observation>::start(dir.path("observations.jsonl"), |_| {}).unwrap();
    let recorder = owner.recorder();
    for (at, since) in [(0, 0), (60, 0)] {
        assert!(recorder.append(Observation { evidence: event(0, at, Eligibility::Allowed), approval_generation: Some(1),
            observation: ObservationKind::Snapshot { ordinary_permission: Some(Bounds::new(SessionTimeUs(since), SessionTimeUs(at)).unwrap()) } }));
    }
    for (lo, hi) in [(20, 40), (30, 50)] {
        let mut evidence = event(0, lo, Eligibility::Unknown);
        evidence.scope = Scope::Attempt;
        evidence.bounds.latest = SessionTimeUs(hi);
        assert!(recorder.append(Observation { evidence, observation: ObservationKind::Foreground, approval_generation: None }));
    }
    let sealed = owner.seal().unwrap();
    let original = fs::read(&sealed.path).unwrap();
    let sources = sealed.sources(&dir.path("source-order")).unwrap();
    let resolved = sources.resolve(1, &dir.path("resolved")).unwrap();
    let mut records = Records::<Evidence>::open(&resolved.starts).unwrap();
    let rows = records.by_ref().collect::<Vec<_>>(); records.check().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows.iter().filter(|e| e.settled_by == Some(2)).count(), 1);
    let output = dir.path("allowed.jsonl");
    resolved.write_allowed(1, span(0, 100), &output).unwrap();
    let runs = fs::read_to_string(output).unwrap().lines()
        .map(|line| serde_json::from_str::<Span>(line).unwrap()).collect::<Vec<_>>();
    assert_eq!(runs, vec![span(0, 20), span(50, 100)]);
    assert_eq!(fs::read(&sealed.path).unwrap(), original);
}

#[test]
fn source_ingress_cannot_claim_a_derived_settled_state() {
    use super::super::reconcile::ObservationKind;
    let dir = Directory::new();
    let owner = Owner::<Observation>::start(dir.path("observations.jsonl"), |_| {}).unwrap();
    let mut evidence = event(0, 0, Eligibility::Allowed); evidence.settled_by = Some(1);
    assert!(!owner.recorder().append(Observation { evidence, approval_generation: Some(1), observation: ObservationKind::Snapshot {
        ordinary_permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap()),
    } }));
    assert!(owner.seal().is_err());
}

#[test]
fn truncated_sorted_source_cannot_authorize_a_resolved_history() {
    use super::super::reconcile::ObservationKind;
    let dir = Directory::new();
    let owner = Owner::<Observation>::start(dir.path("observations.jsonl"), |_| {}).unwrap();
    let recorder = owner.recorder();
    assert!(recorder.append(Observation { evidence: event(0, 0, Eligibility::Allowed), approval_generation: Some(1), observation: ObservationKind::Snapshot {
        ordinary_permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap()),
    } }));
    let mut unknown = event(0, 20, Eligibility::Unknown); unknown.scope = Scope::Attempt;
    assert!(recorder.append(Observation { evidence: unknown, observation: ObservationKind::Foreground, approval_generation: None }));
    let sources = owner.seal().unwrap().sources(&dir.path("ordered")).unwrap();
    let contents = fs::read(&sources.starts).unwrap();
    let first_row_end = contents.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    File::options().write(true).open(&sources.starts).unwrap().set_len(first_row_end as u64).unwrap();
    assert!(sources.resolve(1, &dir.path("resolved")).is_err());
}

#[test]
fn provisional_flush_does_not_close_or_expand_its_accepted_prefix() {
    use super::super::raw::{Capture, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let clock = ClockOrigin { origin_qpc: QpcTick(0),
        qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
    let owner = Owner::start(dir.path("live.jsonl"), |_| {}).unwrap();
    let capture = Capture { clock, recorder: owner.recorder() };
    capture.append(QpcTick(10), Source::Barrier);
    let prefix = owner.snapshot(&|| Ok(())).unwrap();
    capture.append(QpcTick(20), Source::Barrier);
    let normalized = prefix.normalize(clock, &dir.path("prefix.jsonl"), || Ok(())).unwrap();
    assert_eq!(normalized.records.revision, 1);
    assert_eq!(fs::read_to_string(&normalized.records.path).unwrap().lines().count(), 1);
    let sealed = owner.seal().unwrap();
    assert_eq!(sealed.revision(), 2);
    let final_records = sealed.normalize(clock, &dir.path("final.jsonl"), || Ok(())).unwrap();
    assert_eq!(fs::read_to_string(final_records.path).unwrap().lines().count(), 2);
}

#[test]
fn canceled_external_sort_cannot_produce_a_final_index() {
    use std::cell::Cell;
    let dir = Directory::new();
    let records = (1..=CHUNK_RECORDS as u64 + 2).map(|revision|
        event(revision, revision as i64, Eligibility::Allowed)).collect::<Vec<_>>();
    let sealed = fixture(&dir, &records, records.len() as u64);
    let calls = Cell::new(0);
    let check = || {
        calls.set(calls.get() + 1);
        if calls.get() > 5 { Err(io::Error::other("shutdown")) } else { Ok(()) }
    };
    assert!(sort::<Evidence>(&sealed.path, &dir.0, "canceled", false,
        Validation::Original(sealed.revision), &check).is_err());
}

#[test]
fn durable_snapshot_reuse_requires_ack_and_rejects_closed_or_invalidated_ingress() {
    for invalidate in [false, true] {
        let dir = Directory::new();
        let owner = Owner::<Evidence>::start(dir.path("durable.jsonl"), |_| {}).unwrap();
        let recorder = owner.recorder();
        assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 0);
        assert_eq!(recorder.snapshot_counts(), (1, 0), "even an empty prefix needs its first flush");
        assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 0);
        assert_eq!(recorder.snapshot_counts(), (1, 1));
        assert!(recorder.append(event(0, 10, Eligibility::Allowed)));
        assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 1);
        assert_eq!(recorder.snapshot_counts(), (2, 1));
        assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 1);
        assert_eq!(recorder.snapshot_counts(), (2, 2));
        if invalidate {
            recorder.invalidate();
            assert!(recorder.snapshot(&|| Ok(())).is_err());
            assert!(owner.seal().is_err());
        } else {
            owner.seal().unwrap();
            assert!(recorder.snapshot(&|| Ok(())).is_err());
        }
    }
}

#[test]
fn older_flush_completion_cannot_claim_new_appends_or_regress_newer_ack() {
    for newer_ack_first in [false, true] {
        let dir = Directory::new();
        let owner = Owner::<Evidence>::start(dir.path("racing.jsonl"), |_| {}).unwrap();
        let recorder = owner.recorder();
        assert!(recorder.append(event(0, 10, Eligibility::Allowed)));
        let (entered, waiting) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let old = recorder.clone();
            let task = scope.spawn(move || {
                let calls = std::cell::Cell::new(0);
                old.snapshot(&|| {
                    calls.set(calls.get() + 1);
                    // First check is before enqueue; the second is before receiving
                    // its acknowledgement. No ingress lock is held here.
                    if calls.get() == 2 { entered.send(()).unwrap(); resume.recv_timeout(std::time::Duration::from_secs(10)).unwrap(); }
                    Ok(())
                }).unwrap().records.revision
            });
            waiting.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            assert_eq!(recorder.ingress.lock().unwrap().durable_revision, None);
            assert!(recorder.append(event(0, 20, Eligibility::Forbidden)));
            if newer_ack_first {
                assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 2);
            }
            release.send(()).unwrap();
            assert_eq!(task.join().unwrap(), 1, "old flush only proves its captured prefix");
        });
        if !newer_ack_first {
            assert_eq!(recorder.ingress.lock().unwrap().durable_revision, Some(1), "old acknowledgement must not cover the new append");
            assert_eq!(recorder.snapshot_counts(), (1, 0));
            assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 2);
            assert_eq!(recorder.snapshot_counts(), (2, 0));
        }
        assert_eq!(recorder.ingress.lock().unwrap().durable_revision, Some(2));
        assert_eq!(recorder.snapshot(&|| Ok(())).unwrap().records.revision, 2);
        assert_eq!(recorder.snapshot_counts(), (2, 1));
        owner.seal().unwrap();
    }
}

#[test]
fn cancelled_flush_wait_does_not_cache_unobserved_acknowledgement() {
    let dir = Directory::new();
    let owner = Owner::<Evidence>::start(dir.path("cancelled.jsonl"), |_| {}).unwrap();
    let recorder = owner.recorder();
    let calls = std::cell::Cell::new(0);
    assert!(recorder.snapshot(&|| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(()) }
    }).is_err());
    assert_eq!(recorder.ingress.lock().unwrap().durable_revision, None);
    recorder.snapshot(&|| Ok(())).unwrap();
    assert_eq!(recorder.snapshot_counts(), (2, 0));
    owner.seal().unwrap();
}
