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
fn evidence_fifo_drops_oldest_without_failing_the_sender() {
    for request_prefix in [false, true] {
        let dir = Directory::new();
        let mut group = JournalGroup::default();
        let owner = Owner::in_group(&mut group, dir.path("overflow.jsonl"), |_| {});
        let recorder = owner.recorder();
        for n in 0..EVIDENCE_CAPACITY {
            assert!(recorder.append(event(0, n as i64, Eligibility::Allowed)));
        }
        let (reply, result) = mpsc::sync_channel(1);
        if request_prefix {
            assert!(recorder.send(Command::Prefix { kind: Flush::Buffered, published: None, reply: PrefixReply::Final(reply) }));
        } else {
            assert!(recorder.append(event(0, EVIDENCE_CAPACITY as i64, Eligibility::Forbidden)));
        }
        assert!(!recorder.failed());
        recorder.input.close();
        group.finish();
        let sealed = owner.seal().unwrap();
        let rows = EVIDENCE_CAPACITY - usize::from(request_prefix);
        assert_eq!(sealed.revision(), rows as u64);
        if request_prefix {
            let prefix = result.try_recv().unwrap();
            assert_eq!(prefix.rows, sealed.revision());
            assert_eq!(prefix.bytes, fs::metadata(&sealed.path).unwrap().len());
        }
        let mut records = Records::<Evidence>::open(&sealed.path).unwrap();
        for n in 1..=rows {
            let record = records.read().unwrap().unwrap();
            assert_eq!(record.bounds.earliest, SessionTimeUs(n as i64));
            assert_eq!(record.revision, n as u64);
        }
        assert!(records.read().unwrap().is_none());
    }
}

#[test]
fn displaced_prefix_closes_its_reply_and_preserves_surviving_appends() {
    let dir = Directory::new();
    let mut group = JournalGroup::default();
    let owner = Owner::in_group(&mut group, dir.path("evicted-request.jsonl"), |_| {});
    let recorder = owner.recorder();
    let (reply, result) = mpsc::sync_channel(1);
    assert!(recorder.send(Command::Prefix { kind: Flush::Buffered, published: None, reply: PrefixReply::Final(reply) }));
    for n in 0..EVIDENCE_CAPACITY {
        assert!(recorder.append(event(0, n as i64, Eligibility::Allowed)));
    }
    assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    recorder.input.close();
    group.finish();
    assert_eq!(owner.seal().unwrap().revision(), EVIDENCE_CAPACITY as u64);
}

#[test]
fn native_journal_preserves_source_qpc_through_normalization() {
    use super::super::raw::{Capture, Read, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let session = ClockOrigin { origin_qpc: QpcTick(100), qpc_frequency: frequency };
    let owner = Owner::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let capture = Capture { observer_qpc: QpcTick(10), frequency, recorder: owner.recorder() };
    capture.append(QpcTick(100), Source::Snapshot { read: Read { clock: session, before: QpcTick(100), after: QpcTick(100) },
        admission: 1, permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(0)).unwrap()), generation: Some(1) });
    capture.append(QpcTick(150), Source::Snapshot { read: Read { clock: session, before: QpcTick(149), after: QpcTick(150) },
        admission: 1, permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(50)).unwrap()), generation: Some(1) });
    // Both delayed callbacks follow the newer checked read. Their source
    // chronology survives even though their receipt chronology differs.
    for (lo, hi, receipt) in [(120, 122, 180), (140, 142, 175)] {
        capture.append(QpcTick(receipt), Source::Transition { foreground: true, prohibited: None, source_tick: None,
            anchor: None, bounds: Some((QpcTick(lo), QpcTick(hi))) });
    }
    let sealed = owner.seal().unwrap();
    let raw: Vec<serde_json::Value> = fs::read_to_string(dir.path("native.jsonl")).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(raw[3]["received"], 175);
    assert_eq!(raw[3]["journal_qpc"], 180);
    assert!(raw[3].get("recv_t_us").is_none());
    assert!(raw[3].get("staging_clock").is_none());
    let normalized = sealed.normalize(session, &dir.path("normalized.jsonl"), || Ok(())).unwrap();
    let mut records = Records::<Observation>::open(&normalized.path).unwrap();
    let rows = records.by_ref().collect::<Vec<_>>(); records.check().unwrap();
    assert_eq!(rows.iter().map(|r| r.evidence.revision).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(rows[1].evidence.bounds, Bounds::new(SessionTimeUs(49), SessionTimeUs(50)).unwrap());
    assert_eq!(rows[2].evidence.bounds, Bounds::new(SessionTimeUs(20), SessionTimeUs(22)).unwrap());
    assert_eq!(rows[3].evidence.received, SessionTimeUs(75));
    let ordered = normalized.sources(&dir.path("source")).unwrap().resolve(1, &dir.path("resolved")).unwrap();
    for (lo, hi, allowed) in [(45,46,true), (30,31,false)] {
        assert_eq!(ordered_capture(&ordered, lo, hi), allowed);
    }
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
fn exact_admission_boundaries_keep_source_order_across_prefix_and_seal() {
    use super::super::raw::{Capture, Raw, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let clock = ClockOrigin { origin_qpc: QpcTick(100), qpc_frequency: frequency };
    let owner = Owner::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let capture = Capture { observer_qpc: QpcTick(90), frequency, recorder: owner.recorder() };
    let boundary = |admission, at, allowed| Source::Boundary { admission, at: QpcTick(at), allowed };
    for source in [boundary(0, 100, true), boundary(1, 101, false)] {
        let row = Raw { legacy_frequency: None, observer_qpc: QpcTick(90), revision: 1, received: QpcTick(100), source };
        assert!(row.normalize(clock).is_none());
    }
    // A delayed close, an old opening delivered again and conflicting
    // events at one tick must not overwrite one another by delivery order.
    for (epoch, at, received, allowed) in [
        (1, 100, 110, true), (1, 140, 150, true), (2, 160, 165, true),
        (1, 120, 180, false), (1, 100, 181, true), (1, 150, 182, false), (1, 150, 183, true),
    ] {
        capture.append(QpcTick(received), boundary(epoch, at, allowed));
    }
    let check = |source: &SourceOrder| -> io::Result<()> {
        for (epoch, expected) in [(1, vec![span(0, 20), span(40, 50)]), (2, vec![span(0, 100)])] {
            source.with_resolved(epoch, &dir.path("resolved"), &|| Ok(()), |ordered| {
                let mut runs = Vec::new();
                ordered.emit_allowed_checked(epoch, span(0, 100), |run| { runs.push(run); Ok(()) }, &|| Ok(()))?;
                assert_eq!(runs, expected);
                Ok(())
            })?;
        }
        Ok(())
    };
    let prefix = capture.recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap();
    prefix.with_source(clock, &dir.path("prefix"), &|| Ok(()), |source| check(&source)).unwrap();
    let sealed = owner.seal().unwrap();
    let normalized = sealed.normalize(clock, &dir.path("normalized.jsonl"), || Ok(())).unwrap();
    let mut records = Records::<Observation>::open(&normalized.path).unwrap();
    let rows = records.by_ref().collect::<Vec<_>>();
    records.check().unwrap();
    assert_eq!(rows[3].evidence.bounds, Bounds { earliest: SessionTimeUs(20), latest: SessionTimeUs(20) });
    assert_eq!(rows[3].evidence.received, SessionTimeUs(80));
    assert_eq!(rows[3].evidence.scope, Scope::Admission(1));
    assert!(rows[3].approval_generation.is_none());
    check(&normalized.sources(&dir.path("sealed")).unwrap()).unwrap();
}

#[test]
fn native_receipt_before_start_normalizes_to_negative_session_time() {
    use super::super::raw::{Capture, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let owner = Owner::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let capture = Capture { observer_qpc: QpcTick(10), frequency, recorder: owner.recorder() };
    capture.append(QpcTick(20), Source::Transition { foreground: true, prohibited: None,
        source_tick: None, anchor: None, bounds: None });
    let sealed = owner.seal().unwrap();
    let origin = ClockOrigin { origin_qpc: QpcTick(20_020), qpc_frequency: frequency };
    let normalized = sealed.normalize(origin, &dir.path("normalized.jsonl"), || Ok(())).unwrap();
    let mut records = Records::<Observation>::open(&normalized.path).unwrap();
    let event = records.next().unwrap();
    assert_eq!(event.evidence.received, SessionTimeUs(-20_000));
    assert_eq!(event.evidence.bounds, Bounds::new(SessionTimeUs(-20_010), SessionTimeUs(-20_000)).unwrap());
    assert!(records.next().is_none());
    records.check().unwrap();
}

#[test]
fn legacy_native_journal_checks_staging_envelope_before_normalization() {
    use super::super::raw::{Raw, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let clock = ClockOrigin { origin_qpc: QpcTick(10), qpc_frequency: frequency };
    let envelope = Evidence { revision: 1, scope: Scope::Attempt, eligibility: Eligibility::Unknown,
        bounds: Bounds::new(SessionTimeUs(40), SessionTimeUs(40)).unwrap(), received: SessionTimeUs(40), settled_by: None };
    let mut row = serde_json::json!({ "envelope": envelope, "staging_clock": clock, "received": 50, "source": Source::Barrier });
    let raw: Raw = serde_json::from_value(row.clone()).unwrap();
    let session = ClockOrigin { origin_qpc: QpcTick(70), ..clock };
    assert_eq!(raw.normalize(session).unwrap().evidence.received, SessionTimeUs(-20));
    assert!(raw.normalize(ClockOrigin { qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN), ..session }).is_none());
    row["envelope"]["received"] = 41.into();
    assert!(serde_json::from_value::<Raw>(row).is_err());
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

fn ordered_capture(ordered: &Ordered, lo: i64, hi: i64) -> bool {
    use super::super::{domains::Domain, history::{Permission, PermissionBatch}};
    let source = crate::package::metadata::SelectedSourceKind::Ordinary;
    let domain = Domain { epoch: 1, span: span(0,100), source };
    let request = Permission::Capture(Bounds::new(SessionTimeUs(lo),SessionTimeUs(hi)).unwrap());
    PermissionBatch::build(domain, Some(ordered), vec![request], &|| Ok(())).unwrap()
        .permits(1, source, request).unwrap()
}

#[test]
fn ordered_runs_keep_capture_and_display_boundaries() {
    let dir = Directory::new();
    use Eligibility::*;
    let ordered = fixture(&dir, &[event(1, 0, Allowed), event(2, 20, Forbidden), event(3, 80, Allowed)], 3)
        .order(&dir.path("ordered")).unwrap();
    for (lo, hi, allowed) in [(0, 0, true), (10, 19, true), (19, 20, false),
        (20, 20, false), (79, 80, false), (80, 99, true), (99, 100, false)] {
        assert_eq!(ordered_capture(&ordered, lo, hi), allowed);
    }
    let mut fragments = Vec::new();
    ordered.emit_allowed_checked(1, span(0,100), |run| {
        if let Some(part) = run.intersect(span(10,90)) { fragments.push(part); }
        Ok(())
    }, &|| Ok(())).unwrap();
    assert_eq!(fragments, vec![span(10,20), span(80,90)]);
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
    let capture = Capture { observer_qpc: clock.origin_qpc, frequency: clock.qpc_frequency, recorder: owner.recorder() };
    capture.append(QpcTick(10), Source::Barrier);
    let prefix = owner.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap();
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
fn durable_snapshot_reuses_flushed_prefix_and_rejects_closed_or_invalidated_ingress() {
    for invalidate in [false, true] {
        let dir = Directory::new();
        let owner = Owner::<Evidence>::start(dir.path("durable.jsonl"), |_| {}).unwrap();
        let recorder = owner.recorder();
        assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 0);
        assert_eq!(recorder.snapshot_counts(), (1, 0), "even an empty prefix needs its first flush");
        assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 0);
        assert_eq!(recorder.snapshot_counts(), (1, 1));
        assert!(recorder.append(event(0, 10, Eligibility::Allowed)));
        assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 1);
        assert_eq!(recorder.snapshot_counts(), (2, 1));
        assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 1);
        assert_eq!(recorder.snapshot_counts(), (2, 2));
        if invalidate {
            recorder.invalidate();
            assert!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).is_err());
            assert!(owner.seal().is_err());
        } else {
            let sealed = owner.seal().unwrap();
            assert!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).is_err());
            assert!(sealed.check().is_ok());
            recorder.invalidate();
            assert!(sealed.check().is_err());
        }
    }
}

#[test]
fn disk_sync_outside_a_prefix_request_covers_only_the_written_rows() {
    let dir = Directory::new();
    let mut group = JournalGroup::default();
    let owner = Owner::<Evidence>::in_group(&mut group, dir.path("scheduled.jsonl"), |_| {});
    let recorder = owner.recorder();
    assert!(recorder.append(event(0, 10, Eligibility::Allowed)));
    recorder.service_history(Box::new(|file| {
        file.flush(Flush::Os).unwrap();
        false
    })).unwrap();
    let _ = group.service();
    for expected in [1, 2] {
        let (reply, result) = mpsc::sync_channel(1);
        assert!(recorder.send(Command::Prefix { kind: Flush::Os, published: None, reply: PrefixReply::Final(reply) }));
        let (inspect, state) = mpsc::sync_channel(1);
        assert!(recorder.send(Command::Inspect(inspect)));
        let _ = group.service();
        assert_eq!(result.try_recv().unwrap().rows, expected);
        assert_eq!(state.try_recv().unwrap(), (Some(expected), (expected - 1, 1)));
        if expected == 1 { assert!(recorder.append(event(0, 20, Eligibility::Forbidden))); }
    }
    recorder.input.close();
    group.finish();
    assert_eq!(owner.seal().unwrap().revision(), 2);
}

#[test]
fn buffered_prefix_has_exact_rows_and_bytes_without_claiming_durability() {
    let dir = Directory::new();
    let path = dir.path("readable.jsonl");
    let owner = Owner::<Evidence>::start(path.clone(), |_| {}).unwrap();
    let recorder = owner.recorder();
    assert!(recorder.append(event(0, 10, Eligibility::Allowed)));
    let first = recorder.snapshot(Flush::Buffered, &|| Ok(())).unwrap();
    assert_eq!(first.bytes, fs::metadata(&path).unwrap().len());
    assert_eq!(recorder.state().0, None);
    assert_eq!(recorder.snapshot(Flush::Buffered, &|| Ok(())).unwrap().bytes, first.bytes);
    assert_eq!(recorder.snapshot_counts(), (1, 1));
    let durable = recorder.snapshot(Flush::Os, &|| Ok(())).unwrap();
    assert_eq!(durable.bytes, first.bytes);
    assert_eq!(recorder.snapshot_counts(), (2, 1));
    assert!(recorder.append(event(0, 20, Eligibility::Forbidden)));
    let second = recorder.snapshot(Flush::Buffered, &|| Ok(())).unwrap();
    assert_eq!((first.revision(), second.revision()), (1, 2));
    // A caller can still hold the previous boundary. Reuse the writer's
    // current one without another flush or a false durability claim.
    let wake = Arc::new(fifo::Wake::default());
    wake.bind();
    let reused = recorder.live_snapshot(Some(first.readable_prefix()), &wake, || Ok(()), || None).unwrap();
    assert_eq!((reused.revision(), reused.bytes), (second.revision(), second.bytes));
    assert_eq!(recorder.snapshot_counts(), (3, 2));
    assert!(first.bytes < second.bytes);
    assert_eq!(recorder.state().0, Some(1));
    owner.seal().unwrap();
}

#[test]
fn paused_reader_keeps_original_prefix_across_new_appends() {
    for flush_before_resume in [false, true] {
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
                old.snapshot(crate::package::journal::Flush::Os, &|| {
                    calls.set(calls.get() + 1);
                    // Hold the reader after receipt. The writer remains free to append.
                    if calls.get() == 2 { entered.send(()).unwrap(); resume.recv_timeout(std::time::Duration::from_secs(10)).unwrap(); }
                    Ok(())
                }).unwrap().records.revision
            });
            waiting.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            assert_eq!(recorder.state().0, Some(1));
            assert!(recorder.append(event(0, 20, Eligibility::Forbidden)));
            if flush_before_resume {
                assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 2);
            }
            release.send(()).unwrap();
            assert_eq!(task.join().unwrap(), 1, "old flush only proves its captured prefix");
        });
        if !flush_before_resume {
            assert_eq!(recorder.state().0, Some(1), "first flush must not cover the new append");
            assert_eq!(recorder.snapshot_counts(), (1, 0));
            assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 2);
            assert_eq!(recorder.snapshot_counts(), (2, 0));
        }
        assert_eq!(recorder.state().0, Some(2));
        assert_eq!(recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap().records.revision, 2);
        assert_eq!(recorder.snapshot_counts(), (2, 1));
        owner.seal().unwrap();
    }
}

#[test]
fn seal_preserves_prefix_reply_already_admitted_to_writer_fifo() {
    for kind in [Flush::Buffered, Flush::Os] {
        let dir = Directory::new();
        let owner = Owner::<Evidence>::start(dir.path("seal-race.jsonl"), |_| {}).unwrap();
        let recorder = owner.recorder();
        assert!(recorder.append(event(0, 10, Eligibility::Allowed)));
        let (reply, result) = mpsc::sync_channel(1);
        recorder.request_prefix(kind, None, PrefixReply::Final(reply)).unwrap();
        let sealed = owner.seal().unwrap();
        let prefix = result.try_recv().unwrap();
        assert_eq!(prefix.rows, sealed.revision());
        assert_eq!(prefix.bytes, fs::metadata(&sealed.path).unwrap().len());
    }
}

#[test]
fn durable_reply_cannot_evict_evidence_from_full_input() {
    let dir = Directory::new();
    let mut group = JournalGroup::default();
    let owner = Owner::<Evidence>::in_group(&mut group, dir.path("full-input.jsonl"), |_| {});
    let recorder = owner.recorder();
    // Admit the request before servicing the group. No timeout or second
    // cancellation check is required to establish this ordering.
    let (reply, result) = mpsc::sync_channel(1);
    recorder.request_prefix(Flush::Os, None, PrefixReply::Final(reply)).unwrap();
    let _ = group.service();
    for n in 0..EVIDENCE_CAPACITY {
        assert!(recorder.append(event(0, n as i64, Eligibility::Allowed)));
    }
    assert_eq!(result.try_recv().unwrap().rows, 0);
    recorder.input.close();
    group.finish();
    assert_eq!(owner.seal().unwrap().revision(), EVIDENCE_CAPACITY as u64);
}

#[test]
fn cancelled_reader_leaves_completed_writer_flush_reusable() {
    let dir = Directory::new();
    let owner = Owner::<Evidence>::start(dir.path("cancelled.jsonl"), |_| {}).unwrap();
    let recorder = owner.recorder();
    let calls = std::cell::Cell::new(0);
    assert!(recorder.snapshot(crate::package::journal::Flush::Os, &|| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(()) }
    }).is_err());
    assert_eq!(recorder.state().0, Some(0));
    recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap();
    assert_eq!(recorder.snapshot_counts(), (1, 1));
    owner.seal().unwrap();
}

fn with_correction_source<R>(raw: &Path, prefix: ReadablePrefix,
    clock: crate::protocol::ClockOrigin, directory: &Path, check: &dyn Fn() -> io::Result<()>,
    work: impl FnOnce(SourceOrder) -> io::Result<R>) -> io::Result<R> {
    let source = Provisional { bytes: prefix.bytes, records: Sealed::<super::super::raw::Raw> {
        path: raw.to_owned(), revision: prefix.rows, failed: Arc::new(AtomicBool::new(false)), _record: PhantomData,
    } };
    source.with_source(clock, directory, check, work)
}

#[test]
fn correction_source_uses_native_prefix_source_order_and_cleans_job_files() {
    use super::super::{raw::{Raw, Read, Source}, domains::Domain, history::{Permission, PermissionBatch}};
    use crate::{package::{journal::ReadablePrefix, metadata::SelectedSourceKind}, protocol::{ClockOrigin, QpcFrequency, QpcTick}};
    let dir = Directory::new();
    let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
    let raw = |revision, received, source| Raw { legacy_frequency: None, revision, observer_qpc: clock.origin_qpc, received: QpcTick(received), source };
    let snapshot = |at| Source::Snapshot { read: Read { clock, before: QpcTick(at), after: QpcTick(at) },
        admission: 1, permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(at)).unwrap()), generation: Some(1) };
    let transition = |at| Source::Transition { foreground: true, prohibited: None, source_tick: None, anchor: None,
        bounds: Some((QpcTick(at), QpcTick(at))) };
    let input = [raw(1, 0, snapshot(0)), raw(2, 50, snapshot(50)), raw(3, 80, transition(20)), raw(4, 90, transition(40))];
    let mut bytes = Vec::new();
    for (index, item) in input.into_iter().enumerate() {
        let mut row = serde_json::to_value(item).unwrap(); row["seq"] = serde_json::json!(index + 1);
        write_row(&mut bytes, &row).unwrap();
    }
    let prefix = ReadablePrefix { rows: 4, bytes: bytes.len() as u64 };
    // The later event must not leak into the writer-confirmed correction view.
    let mut later = serde_json::to_value(raw(5, 95, Source::Barrier)).unwrap(); later["seq"] = serde_json::json!(5);
    write_row(&mut bytes, &later).unwrap();
    let path = dir.path("native.jsonl"); fs::write(&path, &bytes).unwrap();
    let job = dir.path("job");
    let domain = Domain { epoch: 1, span: span(0, 100), source: SelectedSourceKind::Ordinary };
    with_correction_source(&path, ReadablePrefix { rows: 0, bytes: 0 }, clock, &job, &|| Ok(()), |source| {
        let scratch = job.join("resolved");
        source.with_resolved(1, &scratch, &|| Ok(()), |ordered| {
            assert!(!scratch.exists());
            let mut runs = Vec::new();
            ordered.emit_allowed_checked(1, domain.span, |run| { runs.push(run); Ok(()) }, &|| Ok(()))?;
            assert_eq!(runs, [domain.span]);
            Ok(())
        })
    }).unwrap();
    with_correction_source(&path, prefix, clock, &job, &|| Ok(()), |source| {
        assert_eq!(source.revision(), 4);
        source.with_resolved(1, &job.join("resolved"), &|| Ok(()), |ordered| {
            let requests = [Permission::Capture(Bounds::new(SessionTimeUs(10), SessionTimeUs(10)).unwrap()),
                Permission::Capture(Bounds::new(SessionTimeUs(30), SessionTimeUs(30)).unwrap()), Permission::Display(span(45, 46))];
            let batch = PermissionBatch::build(domain, Some(ordered), requests.to_vec(), &|| Ok(()))?;
            assert!(batch.permits(1, domain.source, requests[0])?);
            assert!(!batch.permits(1, domain.source, requests[1])?);
            assert!(batch.permits(1, domain.source, Permission::Display(span(40, 100)))?, "post-encode span may be wider than seed inside the same finalized run");
            assert!(!batch.permits(1, domain.source, Permission::Capture(Bounds::new(SessionTimeUs(99), SessionTimeUs(100)).unwrap()))?);
            assert!(batch.retained_runs() <= requests.len());
            for entry in fs::read_dir(job.join("resolved"))? {
                let path = entry?.path();
                assert!(path == ordered.starts || path == ordered.ends);
            }
            Ok(())
        })?;
        assert!(!job.join("resolved").exists());
        Ok(())
    }).unwrap();
    assert!(!job.exists()); assert_eq!(fs::read(path).unwrap(), bytes);
    let failed = dir.path("failed-job");
    let result: io::Result<()> = with_correction_source(&dir.path("native.jsonl"), prefix, clock, &failed, &|| Ok(()), |source| {
        source.with_resolved(1, &failed.join("resolved"), &|| Ok(()), |_| Err(io::Error::other("injected correction failure")))
    });
    assert!(result.unwrap_err().to_string().contains("injected correction failure"));
    assert!(!failed.exists());
    let truncated = dir.path("truncated-job");
    assert!(with_correction_source(&dir.path("native.jsonl"), ReadablePrefix { bytes: prefix.bytes - 1, ..prefix },
        clock, &truncated, &|| Ok(()), |_| Ok(())).is_err());
    assert!(!truncated.exists());
}

#[test]
fn scoped_change_batch_resumes_before_a_stable_read_and_keeps_owner_cursors_independent() {
    use super::super::raw::{Raw, Read, Source};
    use crate::protocol::{ClockOrigin, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
    let limit = CHUNK_RECORDS as u64;
    let path = dir.path("native.jsonl");
    let mut writer = BufWriter::new(File::create_new(&path).unwrap());
    // Repeat the last admission with the same grant across the chunk boundary,
    // then change the first admission and a previously unseen one.
    for (index, epoch) in (1..=limit).chain([limit, 1, limit + 1]).enumerate() {
        let at = index as i64;
        let point = SessionTimeUs(at);
        let raw = Raw { legacy_frequency: None, revision: index as u64 + 1, observer_qpc: clock.origin_qpc, received: QpcTick(at), source: Source::Snapshot {
            read: Read { clock, before: QpcTick(at), after: QpcTick(at) }, admission: epoch,
            permission: Bounds::new(SessionTimeUs(0), point), generation: Some(epoch) } };
        write_row(&mut writer, &raw).unwrap();
    }
    writer.flush().unwrap();
    drop(writer);
    let through = limit + 3;
    let prefix = Provisional { bytes: fs::metadata(&path).unwrap().len(), records: Sealed {
        path, revision: through, failed: Arc::new(AtomicBool::new(false)), _record: PhantomData } };
    let mut store = incremental::Store::live(clock);
    let mut video = incremental::ScopedChanges { start: store.native_cursor(), through };
    let cancelled = store.advance_with(&prefix, &mut |read| {
        assert!(read()?.is_some());
        Err(io::Error::from(io::ErrorKind::Interrupted))
    }, &|| Ok(()));
    assert_eq!(cancelled.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(store.revision(), 0);
    store.advance_with(&prefix, &mut |read| { while read()?.is_some() {} Ok(()) }, &|| Ok(())).unwrap();
    assert_eq!(store.revision(), through);
    let mut png = video;
    let (first, more) = video.take_batch(&prefix, clock, &|| Ok(())).unwrap();
    assert!(more);
    assert_eq!(first, (1..=limit).collect());
    let (second, more) = video.take_batch(&prefix, clock, &|| Ok(())).unwrap();
    assert!(!more);
    assert_eq!(second, [1, limit + 1].into_iter().collect());
    assert_eq!(png.take_batch(&prefix, clock, &|| Ok(())).unwrap(), (first, true));
}

#[test]
fn correction_source_crosses_sort_chunks_without_an_extra_normalized_file() {
    use super::super::raw::{Raw, Read, Source};
    use crate::{package::journal::ReadablePrefix, protocol::{ClockOrigin, QpcFrequency, QpcTick}};
    let dir = Directory::new();
    let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
    let count = CHUNK_RECORDS * (MERGE_FAN_IN as usize + 1) + 1;
    let mut bytes = Vec::new();
    for index in 0..count {
        let at = (count - index) as i64;
        let raw = Raw { legacy_frequency: None, revision: index as u64 + 1, observer_qpc: clock.origin_qpc, received: QpcTick(at),
            source: Source::Snapshot { read: Read { clock, before: QpcTick(at), after: QpcTick(at) },
                admission: 1, permission: Some(Bounds::new(SessionTimeUs(0), SessionTimeUs(at)).unwrap()), generation: Some(1) } };
        let mut row = serde_json::to_value(raw).unwrap(); row["seq"] = serde_json::json!(index + 1);
        write_row(&mut bytes, &row).unwrap();
    }
    let path = dir.path("native.jsonl"); fs::write(&path, &bytes).unwrap();
    let job = dir.path("job");
    with_correction_source(&path, ReadablePrefix { rows: count as u64, bytes: bytes.len() as u64 }, clock, &job, &|| Ok(()), |source| {
        let mut records = Records::<Observation>::open_checked(&source.starts, &|| Ok(()))?;
        let mut previous = None;
        let mut read = 0;
        while let Some(record) = records.read()? {
            assert!(previous.is_none_or(|old| old < record.evidence.bounds.earliest));
            previous = Some(record.evidence.bounds.earliest); read += 1;
        }
        assert_eq!(read, count);
        assert_eq!(fs::read_dir(&job)?.count(), 1, "only the final existing source run remains");
        Ok(())
    }).unwrap();
    assert!(!job.exists());
}

#[test]
fn correction_permissions_retain_only_seeded_runs_and_preserve_endpoint_rules() {
    use super::super::{domains::Domain, history::{Permission, PermissionBatch}};
    use crate::package::metadata::SelectedSourceKind;
    let dir = Directory::new();
    let count = 4 * CHUNK_RECORDS;
    let events = (0..count).map(|i| event(i as u64 + 1, (i * 10) as i64,
        if i % 2 == 0 { Eligibility::Allowed } else { Eligibility::Forbidden })).collect::<Vec<_>>();
    let sealed = fixture(&dir, &events, count as u64);
    let ordered = sealed.order(&dir.path("ordered")).unwrap();
    let domain = Domain { epoch: 1, span: span(0, (count * 10) as i64), source: SelectedSourceKind::Ordinary };
    let closed = Domain { span: super::super::domains::closed_span(SessionTimeUs(20), SessionTimeUs(20)).unwrap(), ..domain };
    let point = Permission::Capture(Bounds::new(SessionTimeUs(20), SessionTimeUs(20)).unwrap());
    let display = Permission::Display(span(20, 21));
    let empty = PermissionBatch::for_live_requests(closed, &ordered, vec![point, display], &|| Ok(())).unwrap();
    assert!(!empty.permits(1, closed.source, point).unwrap());
    assert!(!empty.permits(1, closed.source, display).unwrap());
    // Unordered, overlapping and duplicate-run seeds must still select just
    // two runs; a seed crossing an exclusion must not retain a fabricated run.
    let requests = [Permission::Display(span(23, 25)),
        Permission::Capture(Bounds::new(SessionTimeUs(401), SessionTimeUs(402)).unwrap()),
        Permission::Display(span(21, 24)), Permission::Capture(Bounds::new(SessionTimeUs(20), SessionTimeUs(29)).unwrap()),
        Permission::Display(span(28, 41))];
    let batch = PermissionBatch::build(domain, Some(&ordered), requests.to_vec(), &|| Ok(())).unwrap();
    assert_eq!(batch.retained_runs(), 2, "unrelated allowed runs are not retained");
    assert!(batch.permits(1, domain.source, Permission::Display(span(20, 30))).unwrap());
    assert!(!batch.permits(1, domain.source, Permission::Capture(Bounds::new(SessionTimeUs(29), SessionTimeUs(30)).unwrap())).unwrap());
    assert!(!batch.permits(1, domain.source, Permission::Display(span(20, 41))).unwrap());
    assert!(batch.permits(2, domain.source, requests[0]).is_err());
    let elevated = Domain { source: SelectedSourceKind::Elevated, ..domain };
    assert!(PermissionBatch::build(elevated, None, requests.to_vec(), &|| Ok(())).is_err());
    let batch = PermissionBatch::build(elevated, Some(&ordered), requests.to_vec(), &|| Ok(())).unwrap();
    assert_eq!(batch.retained_runs(), 2);
    assert!(batch.permits(1, elevated.source, Permission::Display(span(20, 30))).unwrap());
    assert!(!batch.permits(1, elevated.source, Permission::Display(span(20, 41))).unwrap());
    assert!(batch.permits(1, elevated.source, point).unwrap());
    assert!(!batch.permits(1, elevated.source, Permission::Capture(Bounds::new(SessionTimeUs(30), SessionTimeUs(30)).unwrap())).unwrap());
    assert!(!batch.permits(1, elevated.source, Permission::Capture(Bounds { earliest: SessionTimeUs(i64::MAX), latest: SessionTimeUs(i64::MAX) })).unwrap());
}

#[test]
fn raw_bursts_preserve_fifo_and_prefix_boundaries() {
    use super::super::raw::{Raw, Source};
    use crate::protocol::QpcTick;
    assert_eq!((EVIDENCE_CAPACITY, EVIDENCE_BATCH), (10_000, 256));
    for n in [255usize, 256, 257, 1_000, 5_000, 9_999, 10_000, 10_001] {
        for mixed in [false, true] {
            let dir = Directory::new();
            let path = dir.path("burst.jsonl");
            let mut group = JournalGroup::default();
            let owner = Owner::<Raw>::in_group(&mut group, path.clone(), |e| panic!("{e}"));
            let recorder = owner.recorder();
            println!("PERF_LAST phase=evidence_burst n={n} mixed={mixed}");
            let overflow = n > EVIDENCE_CAPACITY;
            let lost_row = overflow && !mixed;
            let mut survivors = Vec::new();
            let mut replies = Vec::new();
            // The group is parked by construction. Prefix occupies an input
            // position of its own, including either side of the batch limit.
            for i in 0..n {
                if mixed && (i == 0 || i % 256 == 255 || i % 256 == 0 || i + 1 == n) {
                    let (reply, result) = mpsc::sync_channel(1);
                    let kind = if i == 255 { Flush::Os } else { Flush::Buffered };
                    assert!(recorder.send(Command::Prefix { kind, published: None, reply: PrefixReply::Final(reply) }));
                    replies.push((i, survivors.len(), result));
                } else {
                    let ok = recorder.append(Raw { legacy_frequency: None, revision: 0,
                        observer_qpc: QpcTick(0), received: QpcTick(i as i64), source: Source::Barrier });
                    assert!(ok);
                    if !lost_row || i != 0 { survivors.push(i); }
                }
            }
            let mut remaining = n.min(EVIDENCE_CAPACITY);
            assert_eq!(recorder.input.counts().depth, remaining);
            assert!(!recorder.failed());
            // Exercise both an open idle producer and Stop with a long tail.
            let stop = n >= 1_000;
            if stop { recorder.input.close(); }
            assert!(group.wake.take());
            let mut visits = 0;
            while remaining != 0 {
                let _ = group.service();
                visits += 1;
                remaining = remaining.saturating_sub(256);
                let actual = recorder.input.counts().depth;
                let pending = group.wake.take();
                if actual != remaining || pending != (remaining != 0) {
                    println!("PERF_LAST phase=evidence_tail n={n} mixed={mixed} expected_depth={remaining} actual_depth={actual} pending={pending}");
                }
                assert_eq!(actual, remaining);
                assert_eq!(pending, remaining != 0);
            }
            if !stop { recorder.input.close(); }
            group.finish();
            let sealed = owner.seal().unwrap();
            assert_eq!(sealed.revision(), survivors.len() as u64);
            println!("PERF_LAST phase=evidence_verify n={n} mixed={mixed} expected_rows={} expected_failed=false actual_failed={}", survivors.len(), recorder.failed());
            let data = fs::read_to_string(path).unwrap();
            let mut bytes = vec![0u64];
            for (row, line) in data.split_inclusive('\n').enumerate() {
                let parsed: Raw = serde_json::from_str(line).unwrap();
                if survivors.get(row).copied() != usize::try_from(parsed.received.0).ok() || parsed.revision != row as u64 + 1 {
                    println!("PERF_LAST phase=evidence_row expected_qpc={:?} actual_qpc={} expected_revision={} actual_revision={}",
                        survivors.get(row), parsed.received.0, row + 1, parsed.revision);
                }
                assert_eq!(parsed.received, QpcTick(survivors[row] as i64));
                assert_eq!(parsed.revision, row as u64 + 1);
                bytes.push(bytes[row] + line.len() as u64);
            }
            assert_eq!(bytes.len(), survivors.len() + 1);
            let prefixes = replies.len();
            for (index, rows, result) in replies {
                if overflow && index == 0 {
                    assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
                } else {
                    let actual = result.try_recv().ok();
                    let expected = ReadablePrefix { rows: rows as u64, bytes: bytes[rows] };
                    if actual != Some(expected) {
                        println!("PERF_LAST phase=evidence_prefix index={index} expected_rows={rows} expected_bytes={} actual_rows={:?} actual_bytes={:?}",
                            expected.bytes, actual.map(|p| p.rows), actual.map(|p| p.bytes));
                    }
                    assert_eq!(actual, Some(expected));
                    assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
                }
            }
            println!("PERF_FIFO evidence n={n} mixed={mixed} visits={visits} rows={} prefixes={prefixes} displaced_data={lost_row} failed=false stop={stop}", survivors.len());
        }
    }
}

#[test]
fn evidence_tail_yields_to_stills_in_the_same_group() {
    let dir = Directory::new();
    let mut group = JournalGroup::default();
    let owner = Owner::in_group(&mut group, dir.path("source.jsonl"), |e| panic!("{e}"));
    let recorder = owner.recorder();
    let path = dir.path("stills.jsonl");
    let (mut ingress, stills) = group.add(StreamId::Stills, path.clone(),
        |e| panic!("{e}"));
    let rotate = group.connect_rotation();
    for i in 0..1000 { assert!(recorder.append(event(0, i, Eligibility::Allowed))); }
    ingress.try_submit(SessionTimeUs(1), serde_json::json!({"n": 1})).unwrap();
    rotate.send(());
    let _ = group.service();
    assert_eq!(recorder.input.counts().depth, 744);
    assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 1);
    drop(ingress);
    recorder.input.close();
    group.finish();
    assert_eq!(stills.finish().unwrap().data_rows, 1);
    assert_eq!(owner.seal().unwrap().revision(), 1000);
}

#[path = "png_prefix_tests.rs"]
mod png_prefix;

#[test]
fn r17_winevent_delayed_prohibition_prefix_and_seal() {
    use super::super::raw::{Capture, Read, Source};
    use crate::protocol::{ClockOrigin, MessageTickAnchor, MessageTickMs, QpcFrequency, QpcTick};
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: frequency };
    // Two possible projections of the same coarse tick. The second anchor
    // would move the lower boundary past a capture at 88 ms.
    for (offset, prohibited) in [(0i64, true), (8_000, true), (0, false), (8_000, false)] {
        let dir = Directory::new();
        let owner = Owner::start(dir.path("native.jsonl"), |_| {}).unwrap();
        let capture = Capture { observer_qpc: QpcTick(0), frequency, recorder: owner.recorder() };
        let grant = |at: i64, generation| Source::Snapshot {
            read: Read { clock, before: QpcTick(at), after: QpcTick(at) }, admission: 1,
            permission: Bounds::new(SessionTimeUs(at), SessionTimeUs(at)), generation: Some(generation),
        };
        capture.append(QpcTick(0), grant(0, 1));
        capture.append(QpcTick(130_000), grant(130_000, 2));
        let snapshot = || capture.recorder.snapshot(crate::package::journal::Flush::Os, &|| Ok(())).unwrap();
        let prior = snapshot();
        let anchor = MessageTickAnchor { qpc: QpcTick(100_000 + offset), tick64_ms: 100, qpc_bracket_ticks: 0 };
        let lo = 83_999 + offset;
        let hi = 116_001 + offset;
        capture.append(QpcTick(150_000), Source::Transition { foreground: true,
            prohibited: Some(prohibited), source_tick: Some(MessageTickMs(100)), anchor: Some(anchor),
            bounds: Some((QpcTick(lo), QpcTick(hi))) });
        let latest = snapshot();
        let runs = |source: &SourceOrder| -> io::Result<Vec<Span>> {
            source.with_resolved(1, &dir.path("resolved"), &|| Ok(()), |ordered| {
                let mut out = Vec::new();
                ordered.emit_allowed_checked(1, span(0, 180_000), |run| { out.push(run); Ok(()) }, &|| Ok(()))?;
                Ok(out)
            })
        };
        let old = prior.with_source(clock, &dir.path("prior"), &|| Ok(()), |source| runs(&source)).unwrap();
        let live = latest.with_source(clock, &dir.path("live"), &|| Ok(()), |source| runs(&source)).unwrap();
        assert_eq!(old, [span(0, 180_000)]);
        if prohibited {
            assert_eq!(live, [span(0, lo), span(130_000, 180_000)]);
        } else {
            assert_eq!(live, old);
        }
        let allowed = live.iter().any(|run| run.contains_point(SessionTimeUs(88_000)));
        assert_eq!(allowed, !prohibited || offset == 8_000);
        let sealed = owner.seal().unwrap();
        let normalized = sealed.normalize(clock, &dir.path("normalized.jsonl"), || Ok(())).unwrap();
        let mut records = Records::<Observation>::open(&normalized.path).unwrap();
        let rows: Vec<_> = records.by_ref().collect();
        records.check().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].evidence.bounds, Bounds::new(SessionTimeUs(lo), SessionTimeUs(hi)).unwrap());
        assert_eq!(rows[2].evidence.received, SessionTimeUs(150_000));
        let replay = runs(&normalized.sources(&dir.path("sealed")).unwrap()).unwrap();
        assert_eq!(live, replay);
        eprintln!("PERF_LAST phase=winevent_replay offset_us={offset} cutoff_us={lo} prohibited={prohibited} probe_88000_allowed={allowed} live_eq_seal=true");
    }
}

#[test]
fn r17_winevent_unknown_bounds_are_not_reconstructed() {
    use super::super::raw::{Capture, Source};
    use crate::protocol::{ClockOrigin, MessageTickAnchor, MessageTickMs, QpcFrequency, QpcTick};
    let dir = Directory::new();
    let frequency = QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap());
    let clock = ClockOrigin { origin_qpc: QpcTick(100), qpc_frequency: frequency };
    let owner = Owner::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let capture = Capture { observer_qpc: QpcTick(90), frequency, recorder: owner.recorder() };
    let anchor = MessageTickAnchor { qpc: QpcTick(180), tick64_ms: 100, qpc_bracket_ticks: 0 };
    for (at, tick, sample) in [(200, None, Some(anchor)), (210, Some(MessageTickMs(100)), None),
        (220, Some(MessageTickMs(0x8000_0064)), Some(anchor))] {
        capture.append(QpcTick(at), Source::Transition { foreground: true, prohibited: Some(true),
            source_tick: tick, anchor: sample, bounds: None });
    }
    let normalized = owner.seal().unwrap().normalize(clock, &dir.path("normalized.jsonl"), || Ok(())).unwrap();
    let mut records = Records::<Observation>::open(&normalized.path).unwrap();
    let rows: Vec<_> = records.by_ref().collect();
    records.check().unwrap();
    assert_eq!(rows.len(), 3);
    for (row, end) in rows.iter().zip([100, 110, 120]) {
        assert_eq!(row.evidence.bounds, Bounds::new(SessionTimeUs(-10), SessionTimeUs(end)).unwrap());
        assert_eq!(row.evidence.eligibility, Eligibility::Unknown);
    }
}

#[test]
fn r17_prefix_final_stalled_writer_checks_only_before_and_after() {
    use std::time::{Duration, Instant};
    for cancel in [false, true] {
        let dir = Directory::new();
        let mut group = JournalGroup::default();
        let owner = Owner::<Evidence>::in_group(&mut group, dir.path("final.jsonl"), |_| {});
        let reader = owner.recorder();
        let checks = AtomicU64::new(0);
        let expired = AtomicBool::new(false);
        group.wake.bind();
        group.wake.take();
        std::thread::scope(|scope| {
            let task = scope.spawn(|| reader.snapshot(Flush::Buffered, &|| {
                checks.fetch_add(1, Ordering::Relaxed);
                if expired.load(Ordering::Acquire) { return Err(io::ErrorKind::TimedOut.into()); }
                Ok(())
            }).map(|p| p.revision()));
            let end = Instant::now() + Duration::from_secs(3);
            while !group.wake.take() && Instant::now() < end { group.wake.wait(Some(end)); }
            let admitted = reader.input.counts().depth;
            expired.store(cancel, Ordering::Release);
            std::thread::sleep(Duration::from_millis(40));
            let during = checks.load(Ordering::Relaxed);
            let waiting = !task.is_finished();
            // Always release the writer before asserting or joining the reader.
            reader.input.close();
            group.finish();
            let outcome = task.join().unwrap();
            assert_eq!(admitted, 1);
            assert!(waiting);
            assert_eq!(during, 1);
            assert_eq!(checks.load(Ordering::Relaxed), 2);
            if cancel { assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::TimedOut); }
            else { assert_eq!(outcome.unwrap(), 0); }
            eprintln!("PERF_LAST phase=prefix_final stalled_ms=40 checks_during={during} expired={cancel}");
        });
        owner.seal().unwrap();
    }
}

#[test]
fn r17_prefix_live_stalled_writer_real_deadline() {
    use std::time::{Duration, Instant};
    let dir = Directory::new();
    let mut group = JournalGroup::default();
    let owner = Owner::<Evidence>::in_group(&mut group, dir.path("deadline.jsonl"), |_| {});
    let reader = owner.recorder();
    let wake = Arc::new(fifo::Wake::default());
    wake.bind();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(60);
    let checks = std::cell::Cell::new(0);
    let err = reader.live_snapshot(None, &wake, || {
        checks.set(checks.get() + 1);
        if Instant::now() >= deadline { Err(io::ErrorKind::TimedOut.into()) } else { Ok(()) }
    }, || Some(deadline)).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(Instant::now() >= deadline);
    eprintln!("PERF_LAST phase=prefix_deadline wait_us={} checks={}", start.elapsed().as_micros(), checks.get());
    // The abandoned reply cannot block later appends or change the sealed tail.
    assert!(reader.append(event(0, 10, Eligibility::Allowed)));
    reader.input.close();
    group.finish();
    assert_eq!(owner.seal().unwrap().revision(), 1);
}

#[test]
fn r17_prefix_live_displaced_request_wakes_reader() {
    let dir = Directory::new();
    let mut group = JournalGroup::default();
    let owner = Owner::<Evidence>::in_group(&mut group, dir.path("displaced.jsonl"), |_| {});
    let reader = owner.recorder();
    let wake = Arc::new(fifo::Wake::default());
    let (reply, result) = fifo::channel_with_capacity(wake.clone(), 1);
    reader.request_prefix(Flush::Buffered, None, PrefixReply::Live(reply)).unwrap();
    assert!(!wake.take());
    for i in 0..EVIDENCE_CAPACITY {
        assert!(reader.append(event(0, i as i64, Eligibility::Allowed)));
    }
    assert!(wake.take());
    assert!(result.is_drained());
    reader.input.close();
    group.finish();
    assert_eq!(owner.seal().unwrap().revision(), EVIDENCE_CAPACITY as u64);
}
