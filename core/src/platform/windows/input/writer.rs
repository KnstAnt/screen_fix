//! The input pump's two journal streams. Each writer owns its ingress with
//! the receipt prefix it has published, so a row is never submitted without
//! advancing that prefix, and neither is reachable apart from the other.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::{
    package::{
        journal::{Flush, HealthRecord, JournalIngress},
        outcome::{HealthKind, LossEvidence, LossScope, SuppressionClass},
        row::RowEnvelope,
    },
    platform::windows::controller::Receipt,
    protocol::{AdmissionEpoch, CoarseTime, MessageTickMs, QpcTick, RecordTime, SessionTimeUs},
};

use super::{ProbeError, clock, unavailable};
use super::super::live_repair::{CLEANUP_INTERVAL, cleanup_before};

/// Receipt order is local to the producer. Only the writer assigns row numbers.
#[derive(Default)]
struct ReceiptPrefix {
    last_receipt: Option<QpcTick>,
    last_time: Option<SessionTimeUs>,
}

impl ReceiptPrefix {
    fn advance(&mut self, received: QpcTick, admitted: SessionTimeUs) -> Result<(), ProbeError> {
        if self.last_receipt.is_some_and(|previous| previous > received) {
            return Err(unavailable("Input receipts are out of order"));
        }
        self.last_receipt = Some(received);
        self.admit(admitted)
    }

    /// A ledger admission raised the stream's receipt without adding a row.
    fn admit(&mut self, admitted: SessionTimeUs) -> Result<(), ProbeError> {
        if self.last_time.is_some_and(|previous| previous > admitted) {
            return Err(unavailable("Input receipts are out of order"));
        }
        self.last_time = Some(admitted);
        Ok(())
    }

    /// `at` raised to the published prefix.
    fn raised(&self, at: SessionTimeUs) -> SessionTimeUs {
        self.last_time.map_or(at, |last| last.max(at))
    }


}

/// The context stream. Every row carries the receipt timing of the poll
/// that wrote it, and takes the next context index.
pub(super) struct ContextWriter {
    prefix: ReceiptPrefix,
    next_index: u64,
    journal: JournalIngress,
}

impl ContextWriter {
    pub(super) fn revoke(&mut self, ranges: Vec<crate::package::journal::InputRange>, deadline: Option<std::time::Instant>) {
        self.journal.revoke_input(ranges, deadline);
    }

    pub(super) fn new(journal: JournalIngress) -> Self {
        Self { prefix: ReceiptPrefix::default(), next_index: 0, journal }
    }

    /// The timing of a context row received at `received`; none before the
    /// admission boundary.
    pub(super) fn timing(receipt: Receipt, received: QpcTick) -> Result<Option<InputTiming>, ProbeError> {
        input_timing(receipt, received, None)
    }

    /// The context index the next row takes.
    pub(super) fn next_index(&self) -> u64 {
        self.next_index
    }

    /// The latest receipt the stream admitted.
    pub(super) fn last_receipt(&self) -> Option<QpcTick> {
        self.prefix.last_receipt
    }

    /// Offer a row in normal capacity; a full stream drops it.
    pub(super) fn event(&mut self, event: Value, timing: InputTiming) -> Result<(), ProbeError> {
        self.send(event, timing, false)
    }

    /// Queue a lifecycle row in reserved capacity.
    pub(super) fn boundary(&mut self, event: Value, timing: InputTiming) -> Result<(), ProbeError> {
        self.send(event, timing, true)
    }

    /// Queue lifecycle rows as one batch.
    pub(super) fn boundaries(&mut self, mut events: Vec<Value>, timing: InputTiming) -> Result<(), ProbeError> {
        let count = events.len();
        for event in &mut events {
            apply_context_envelope(event, timing)?;
        }
        self.journal.submit_boundary(timing.time.recv_t_us, events)?;
        for _ in 0..count {
            self.prefix.advance(timing.received, timing.time.recv_t_us)?;
            self.advance_index()?;
        }
        Ok(())
    }

    fn send(&mut self, mut event: Value, timing: InputTiming, lifecycle: bool) -> Result<(), ProbeError> {
        apply_context_envelope(&mut event, timing)?;
        if lifecycle {
            self.journal.submit_boundary(timing.time.recv_t_us, [event])?;
        } else {
            self.journal.try_submit(timing.time.recv_t_us, event)?;
        }
        self.prefix.advance(timing.received, timing.time.recv_t_us)?;
        self.advance_index()
    }

    fn advance_index(&mut self) -> Result<(), ProbeError> {
        // Control rows use this context index. The journal writer allocates its own sequence.
        self.next_index = self.next_index.checked_add(1)
            .ok_or_else(|| unavailable("The recording event counter overflowed"))?;
        Ok(())
    }

    pub(super) fn submit_health(&mut self, record: HealthRecord) -> Result<(), ProbeError> {
        Ok(self.journal.submit_health(record)?)
    }

    /// Record a context loss admitted at `at` raised to the published prefix.
    pub(super) fn record_loss(&mut self, evidence: LossEvidence, at: SessionTimeUs) -> Result<(), ProbeError> {
        let admitted = self.prefix.raised(at);
        let span = match evidence.scope {
            LossScope::Ordinary(range) => Some((range.first_t_us.0, range.last_t_us.0)),
            LossScope::Sensitive => None,
        };
        crate::devlog::devlog!("context", "loss reason={:?} producer={:?} count={:?} span_us={span:?} sensitive={} admitted_us={}",
            evidence.reason, evidence.producer, evidence.count, span.is_none(), admitted.0);
        Ok(self.journal.record_loss(evidence, admitted)?)
    }

    pub(super) fn record_suppressed(&mut self, class: SuppressionClass, count: u64) {
        self.journal.record_suppressed(class, count);
    }

    /// Emit pending gap entries at `at`.
    pub(super) fn offer_gap(&mut self, at: SessionTimeUs) -> Result<(), ProbeError> {
        self.journal.offer_gap(at)?;
        Ok(())
    }

    pub(super) fn flush_pause(&mut self, at: SessionTimeUs, finished: impl FnOnce() + Send + 'static)
        -> Result<(), ProbeError> {
        self.journal.request_pause_flush(at, finished)?;
        Ok(())
    }

    /// Queue an OS flush through `at` when one is due or `requested`.
    pub(super) fn flush(&mut self, at: SessionTimeUs, requested: bool) -> Result<(), ProbeError> {
        if requested { self.journal.request_flush(Flush::Os, at)?; }
        Ok(())
    }

    pub(super) fn pause(&mut self) {
        self.journal.pause();
    }

    pub(super) fn take_paused_health(&mut self) -> BTreeMap<HealthKind, u64> {
        self.journal.take_paused_health()
    }

    pub(super) fn resume(&mut self) {
        self.journal.resume();
    }

    /// Close the stream at its closing boundary.
    pub(super) fn seal(self, at: SessionTimeUs) -> Result<(), ProbeError> {
        Ok(self.journal.seal(at)?)
    }
}

/// The input stream, published by the gate in receipt order.
pub(super) struct InputWriter {
    next_cleanup: i64,
    prefix: ReceiptPrefix,
    journal: JournalIngress,
}

impl InputWriter {
    const INTERVAL_US: i64 = CLEANUP_INTERVAL.as_micros() as i64;

    fn mature_before(next_cleanup: &mut i64, now: SessionTimeUs) -> Option<SessionTimeUs> {
        if now.0 < *next_cleanup { return None; }
        *next_cleanup = now.0.saturating_add(Self::INTERVAL_US - now.0 % Self::INTERVAL_US);
        Some(cleanup_before(now))
    }

    pub(super) fn cleanup(&mut self, now: SessionTimeUs, context: &mut ContextWriter,
        cuts: impl FnOnce() -> Result<Vec<crate::package::journal::InputRange>, crate::protocol::ClockRangeError>,
    ) -> Result<(), ProbeError> {
        let Some(before) = Self::mature_before(&mut self.next_cleanup, now) else { return Ok(()) };
        let ranges = cuts()?;
        self.journal.input_minute(before, ranges.clone())?;
        context.journal.input_minute(before, ranges)?;
        Ok(())
    }

    pub(super) fn revoke(&mut self, ranges: Vec<crate::package::journal::InputRange>, deadline: Option<std::time::Instant>) {
        self.journal.revoke_input(ranges, deadline);
    }

    pub(super) fn new(journal: JournalIngress) -> Self {
        Self { next_cleanup: Self::INTERVAL_US, prefix: ReceiptPrefix::default(), journal }
    }

    /// The latest receipt the stream published.
    pub(super) fn published(&self) -> Option<SessionTimeUs> {
        self.prefix.last_time
    }

    /// The published prefix, or `boundary` when nothing was published yet.
    pub(super) fn published_or(&self, boundary: SessionTimeUs) -> SessionTimeUs {
        self.prefix.last_time.unwrap_or(boundary)
    }

    /// `at` raised to the published prefix.
    pub(super) fn raised(&self, at: SessionTimeUs) -> SessionTimeUs {
        self.prefix.raised(at)
    }

    pub(super) fn submit(&mut self, at: SessionTimeUs, row: Value) -> Result<(), ProbeError> {
        self.journal.try_submit(at, row)?;
        self.prefix.admit(at)
    }

    pub(super) fn submit_linked(&mut self, at: SessionTimeUs, row: Value, links: Option<crate::package::journal::EventLinks>) -> Result<(), ProbeError> {
        self.journal.submit(at, row, links)?;
        self.prefix.admit(at)
    }

    /// Queue lifecycle rows at `at`; each is queued and advances the prefix.
    pub(super) fn submit_boundary(&mut self, at: SessionTimeUs, rows: Vec<Value>) -> Result<(), ProbeError> {
        if rows.is_empty() { return Ok(()); }
        self.journal.submit_boundary(at, rows)?;
        self.prefix.admit(at)
    }

    /// Write a health condition admitted at its detection raised to the prefix.
    pub(super) fn submit_health(&mut self, record: HealthRecord) -> Result<(), ProbeError> {
        let admitted = self.prefix.raised(record.detected);
        self.journal.submit_health(record)?;
        self.prefix.admit(admitted)
    }

    /// Record a loss admitted at `at` raised to the prefix, which it advances.
    pub(super) fn admit_loss(&mut self, evidence: LossEvidence, at: SessionTimeUs) -> Result<(), ProbeError> {
        let admitted = self.prefix.raised(at);
        self.journal.record_loss(evidence, admitted)?;
        self.prefix.admit(admitted)
    }

    /// Record a loss at `admitted` without advancing the prefix.
    pub(super) fn record_loss(&mut self, evidence: LossEvidence, admitted: SessionTimeUs) -> Result<(), ProbeError> {
        Ok(self.journal.record_loss(evidence, admitted)?)
    }

    pub(super) fn record_suppressed(&mut self, class: SuppressionClass, count: u64) {
        self.journal.record_suppressed(class, count);
    }

    pub(super) fn flush_pause(&mut self, at: SessionTimeUs) -> Result<(), ProbeError> {
        self.journal.request_flush(Flush::Os, at)?;
        Ok(())
    }

    pub(super) fn pause(&mut self) {
        self.journal.pause();
    }

    pub(super) fn take_paused_health(&mut self) -> BTreeMap<HealthKind, u64> {
        self.journal.take_paused_health()
    }

    pub(super) fn resume(&mut self) {
        self.journal.resume();
    }

    /// Close the stream at its closing boundary.
    pub(super) fn seal(self, at: SessionTimeUs) -> Result<(), ProbeError> {
        Ok(self.journal.seal(at)?)
    }
}

/// The receipt timing of one row.
#[derive(Clone, Copy)]
pub(super) struct InputTiming {
    pub(super) time: RecordTime,
    pub(super) received: QpcTick,
    pub(super) admitted_100ns: i64,
    pub(super) epoch: AdmissionEpoch,
}

/// The timing of a record received at `received` with its message `tick`;
/// none before the admission boundary.
pub(super) fn input_timing(
    receipt: Receipt,
    received: QpcTick,
    tick: Option<MessageTickMs>,
) -> Result<Option<InputTiming>, ProbeError> {
    if received < receipt.boundary.qpc {
        return Ok(None);
    }
    let recv_t_us = receipt.clock.time(received)?;
    let coarse = tick.map(CoarseTime::windows_message);
    // A queued message can survive the boundary. Exclude it only when
    // its entire coarse time interval predates admission.
    if coarse.and_then(|coarse| clock::message_tick_estimate(receipt.clock, receipt.tick_anchor, coarse))
        .is_some_and(|estimate| estimate.predates(receipt.boundary.time))
    {
        return Ok(None);
    }
    Ok(Some(InputTiming {
        time: RecordTime { recv_t_us, source_t_us: None, source_uncertainty_us: None, coarse },
        received,
        admitted_100ns: receipt.clock.offset_100ns(received)?,
        epoch: receipt.boundary.epoch,
    }))
}

/// The envelope of a context row. The journal stamps its `recv_t_us`, the
/// receipt it is submitted at. The package format version (manifest v6)
/// versions every row; a row's own `version` is the foreground product version (D-1).
fn apply_context_envelope(event: &mut Value, timing: InputTiming) -> Result<(), ProbeError> {
    RowEnvelope::new(timing.time, None, timing.epoch).write_keeping_tick(event)
        .map_err(|_| unavailable("The input record is not an object"))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use crate::{
        protocol::{ClockOrigin, MessageTickAnchor, QpcFrequency},
        session::AdmissionBoundary,
    };

    use super::*;

    /// A 10 MHz clock whose admission boundary and tick anchor are at 1 s
    /// (tick 1 000 ms, a 1 µs bracket); the record is received at 1.01 s.
    fn timing(received: i64, tick: u32) -> Result<Option<InputTiming>, ProbeError> {
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(10_000_000).expect("nonzero")) };
        let receipt = Receipt {
            qpc: QpcTick(received), clock,
            boundary: AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(10_000_000), time: SessionTimeUs(1_000_000) },
            tick_anchor: Some(MessageTickAnchor { qpc: QpcTick(10_000_000), tick64_ms: 1_000, qpc_bracket_ticks: 10 }),
        };
        input_timing(receipt, QpcTick(received), Some(MessageTickMs(tick)))
    }

    #[test]
    fn r17_id_only_minute_schedule() {
        let mut next = InputWriter::INTERVAL_US;
        for (now, before) in [(9_999_999,None),(10_000_000,Some(-50_000_000)),(10_000_001,None),
            (20_000_000,Some(-40_000_000)), (59_999_999,Some(-1)),(60_000_000,Some(0)),
            (69_999_999,None),(70_000_000,Some(10_000_000)),(70_000_001,None),
            (80_000_000,Some(20_000_000)),(115_000_010,Some(55_000_010)),(115_000_011,None),
            (120_000_000,Some(60_000_000))] {
            assert_eq!(InputWriter::mature_before(&mut next, SessionTimeUs(now)), before.map(SessionTimeUs));
        }
    }

    #[test]
    fn r17_cleanup_input_context_ten_second_publication() {
        use crate::{package::journal::JournalGroup, protocol::StreamId};
        use std::{fs, time::{SystemTime, UNIX_EPOCH}};
        let dir = std::env::temp_dir().join(format!("screen-fix-cleanup-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir).unwrap();
        let paths = [dir.join("input.jsonl"), dir.join("context.jsonl")];
        let mut group = JournalGroup::default();
        let (input, a) = group.add(StreamId::Input, paths[0].clone(), |e| panic!("{e}"));
        let (context, b) = group.add(StreamId::Context, paths[1].clone(), |e| panic!("{e}"));
        let mut input = InputWriter::new(input);
        let mut context = ContextWriter::new(context);
        let times = [9_999_999, 10_000_000, 10_000_001, 20_000_000];
        for t in times {
            let at = SessionTimeUs(t);
            input.journal.try_submit(at, serde_json::json!({"sample":t})).unwrap();
            context.journal.try_submit(at, serde_json::json!({"kind":"display","sample":t})).unwrap();
            let _ = group.service();
        }
        let verify = |count: usize| {
            for path in &paths {
                let text = fs::read_to_string(path).unwrap();
                assert_eq!(text.lines().count(), count);
                for (i, line) in text.lines().enumerate() {
                    let row: Value = serde_json::from_str(line).unwrap();
                    assert_eq!(row["sample"], times[i]);
                    assert_eq!(row["seq"], i as u64 + 1);
                }
            }
        };
        for (now, count) in [(20_000_000,0), (60_000_000,0), (69_999_999,0),
            (70_000_000,1), (70_000_001,1), (79_999_999,1), (80_000_000,3)] {
            assert!(input.cleanup(SessionTimeUs(now), &mut context, || Ok(Vec::new())).is_ok());
            let _ = group.service();
            verify(count);
        }
        input.journal.seal(SessionTimeUs(80_000_000)).unwrap();
        context.journal.seal(SessionTimeUs(80_000_000)).unwrap();
        drop((a, b));
        group.finish();
        verify(4);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_timing_boundary() {
        // Tick 983 ends at 983 000 + 16 000 + 1 µs, wholly before the boundary.
        assert!(matches!(timing(10_100_000, 983), Ok(None)));
        // Tick 984 reaches 1 000 001 µs: it straddles the boundary and is kept.
        assert!(matches!(timing(10_100_000, 984), Ok(Some(kept)) if kept.time.recv_t_us == SessionTimeUs(1_010_000)
            && kept.epoch == AdmissionEpoch(2) && kept.admitted_100ns == 10_100_000));
        // A receipt before the boundary QPC is excluded whatever its tick.
        assert!(matches!(timing(9_999_999, 1_000), Ok(None)));
    }
}
