//! A bounded ingress and one append-only file owner for each logical stream.
//!
//! The ingress keeps a keyed loss ledger outside the data queue. Every pending
//! ledger entry becomes a typed `gap` row before the next row of the stream,
//! at a boundary, or at close. Gap rows never compete with a full data queue
//! for their existence: at worst they stay pending until the ingress tail.
//! Normal entries keep their row and byte budgets. The transport evicts the
//! oldest whole packet at capacity. Only the writer can confirm an append or flush.

use crate::package::diagnostics::cause::technical_error;
#[cfg(test)]
use crate::package::diagnostics::cause::IoFailure;

#[cfg(any(test, feature = "dev-log"))]
use std::sync::atomic::Ordering;

use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use screen_fix_native_observation::fifo;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::{EventRef, MonitorId, SessionTimeUs, StreamId, StreamSequence};

use super::{
    diagnostics::Failure,
    metadata::InputBlind,
    outcome::{DroppedTotal, HealthKind, LossEvidence, LossProducer, LossReason, LossScope,
        OrdinaryLoss, SuppressionClass, UiaOutcome, UiaRead},
    row::{BlindRow, RowCounts, RowKind, RowTally, stamp_receipt},
};

const BUFFER_INTERVAL: Duration = Duration::from_secs(1);
const DISK_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const MAX_ROW_BYTES: usize = 1024 * 1024;
pub(crate) const JOURNAL_CAPACITY: usize = 256;
const MAX_BOUNDARY_ROWS: usize = 512;
const MAX_BOUNDARY_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JournalStep {
    Start,
    Create,
    Order,
    Encode,
    Append,
    /// The room reserved for lifecycle entries was full.
    Reserve,
    BufferedFlush,
    OsFlush,
    Read,
    Rewrite,
    Replace,
    Reopen,
    Close,
}

#[derive(Debug)]
pub(crate) struct JournalError {
    pub(crate) stream: StreamId,
    pub(crate) step: JournalStep,
    pub(crate) source: Option<io::Error>,
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let action = match self.step {
            JournalStep::Start => "start",
            JournalStep::Create => "create",
            JournalStep::Order => "order records in",
            JournalStep::Encode => "encode a record for",
            JournalStep::Append => "append to",
            JournalStep::Reserve => "reserve lifecycle room in",
            JournalStep::BufferedFlush => "flush the buffer of",
            JournalStep::OsFlush => "flush to disk for",
            JournalStep::Read => "read a flushed prefix of",
            JournalStep::Rewrite => "rewrite",
            JournalStep::Replace => "replace",
            JournalStep::Reopen => "reopen",
            JournalStep::Close => "close",
        };
        write!(f, "Could not {action} the {:?} journal.", self.stream)
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|source| source as _)
    }
}

/// Closed totals of one stream. `offered` counts every item that reached a
/// terminal outcome through the ingress: persisted data rows, ledger losses
/// with a known count and policy suppressions.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StreamSummary {
    // Only the contiguous prefix checked before append is exempt at Stop.
    #[serde(skip)]
    pub(crate) settled_through: u64,
    pub rows: u64,
    pub data_rows: u64,
    /// Sum of the known counts of this stream's gap rows.
    pub dropped: u64,
    #[serde(default)]
    pub gap_rows: u64,
    #[serde(default)]
    pub offered: u64,
    #[serde(default)]
    pub health_rows: u64,
    #[serde(default)]
    pub pause_rows: u64,
    #[serde(default)]
    pub blind_rows: u64,
    /// Unapproved-foreground suppression interval rows and their total duration (C5).
    #[serde(default)]
    pub suppressed_interval_rows: u64,
    #[serde(default)]
    pub suppressed_interval_us: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dropped_by_reason: BTreeMap<LossReason, DroppedTotal>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub suppressed_by_class: BTreeMap<SuppressionClass, u64>,
    /// Persisted `still_dropped` rows, by their reason.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unavailable_by_reason: BTreeMap<String, u64>,
    /// Persisted focus and element rows whose UI Automation read has no
    /// element, by read and outcome.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub uia_unavailable: BTreeMap<UiaRead, BTreeMap<UiaOutcome, u64>>,
    /// Health conditions counted instead of written while the stream was paused.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paused_health: BTreeMap<HealthKind, u64>,
    #[serde(default)]
    pub buffered_flushes: u64,
    #[serde(default)]
    pub os_flushes: u64,
    #[serde(default)]
    pub os_flush_max_us: u64,
    pub last_receipt: Option<SessionTimeUs>,
    pub last_data_receipt: Option<SessionTimeUs>,
}

impl StreamSummary {
    /// The terminal outcomes reconcile with `offered` unless a loss count is unknown.
    pub(crate) fn outcome_total(&self) -> Option<u64> {
        let mut total = self.data_rows;
        for dropped in self.dropped_by_reason.values() {
            if dropped.unknown_gaps != 0 || dropped.sensitive_unknown != 0 { return None; }
            total = total.checked_add(dropped.gap_items)?.checked_add(dropped.sensitive_items)?;
        }
        self.suppressed_by_class.values().try_fold(total, |total, count| total.checked_add(*count))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Flush {
    Buffered,
    Os,
}

impl Flush {
    fn step(self) -> JournalStep {
        match self {
            Self::Buffered => JournalStep::BufferedFlush,
            Self::Os => JournalStep::OsFlush,
        }
    }
}

/// One runtime or final health condition. The row's receipt is never null:
/// a condition detected before the session clock exists goes only to diagnostics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HealthRecord {
    pub(crate) kind: HealthKind,
    pub(crate) failure: Failure,
    pub(crate) detected: SessionTimeUs,
    pub(crate) first_affected: Option<SessionTimeUs>,
    pub(crate) ongoing: bool,
    pub(crate) monitor: Option<MonitorId>,
    pub(crate) count: Option<u64>,
}

impl HealthRecord {
    /// One `health` dev.log line; `disposition` says what became of the row.
    pub(crate) fn devlog(&self, disposition: &str) {
        crate::devlog::devlog!("health", "{disposition} {:?} component={} operation={:?} native_code={} monitor={:?} detected_us={} first_affected_us={:?} ongoing={} count={:?}",
            self.kind, self.failure.component().label(), self.failure.operation(),
            crate::devlog::native_code(self.failure.native_code()), self.monitor.map(|monitor| monitor.0),
            self.detected.0, self.first_affected.map(|time| time.0), self.ongoing, self.count);
    }

    fn row(&self, stream: StreamId) -> Value {
        let failure = self.failure.without_report_detail();
        serde_json::json!({
            "kind": RowKind::health(stream),
            "health": self.kind,
            "component": failure.component(),
            "failure": failure,
            "detected_t_us": self.detected,
            "first_affected_t_us": self.first_affected,
            "ongoing": self.ongoing,
            "monitor": self.monitor,
            "count": self.count,
        })
    }
}

pub(crate) const MAX_CAPTURE_HEALTH: usize = 256;
type HealthQueue = Arc<concurrent_queue::ConcurrentQueue<HealthEntry>>;
type CaptureReport = (HealthRecord, Option<SessionTimeUs>);
#[cfg(not(feature = "dev-log"))]
type HealthEntry = CaptureReport;
#[cfg(feature = "dev-log")]
type HealthEntry = (Instant, CaptureReport);

#[cfg(feature = "dev-log")]
struct HealthTraffic {
    capacity: usize,
    traffic: [crate::devlog::traffic::Counts; 2],
}

#[cfg(feature = "dev-log")]
impl HealthTraffic {
    fn counter(&self, record: &HealthRecord) -> &crate::devlog::traffic::Counts {
        &self.traffic[usize::from(record.kind == HealthKind::VideoFailure)]
    }
    fn receive(&self, (at, report): HealthEntry) -> CaptureReport {
        self.counter(&report.0).received(at.elapsed());
        report
    }
    fn report(&self, batch: &mut crate::devlog::Batch) {
        for (index, name) in ["ordinary", "video_failure"].into_iter().enumerate() {
            self.traffic[index].report_into(batch, "health", name, "journal_exit", self.capacity);
        }
    }
}

pub(crate) struct CaptureHealthReceiver(HealthQueue, #[cfg(feature = "dev-log")] Arc<HealthTraffic>);

impl CaptureHealthReceiver {
    fn try_iter(&self) -> impl Iterator<Item = CaptureReport> + '_ {
        let entries = std::iter::from_fn(|| self.0.pop().ok()).take(MAX_CAPTURE_HEALTH);
        #[cfg(feature = "dev-log")]
        let entries = entries.map(|entry| self.1.receive(entry));
        entries
    }
}

impl Drop for CaptureHealthReceiver {
    fn drop(&mut self) {
        // Also covers a failed launch before the Context journal took ownership.
        self.0.close();
    }
}

#[derive(Clone)]
pub(crate) struct CaptureHealthSender {
    send: HealthQueue,
    #[cfg(feature = "dev-log")]
    traffic: Arc<HealthTraffic>,
}

impl CaptureHealthSender {
    pub(crate) fn try_send(&self, report: CaptureReport) -> Result<(), mpsc::TrySendError<CaptureReport>> {
        #[cfg(feature = "dev-log")]
        let counter = self.traffic.counter(&report.0);
        #[cfg(feature = "dev-log")]
        counter.attempts.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "dev-log")]
        let report = (Instant::now(), report);
        match self.send.force_push(report) {
            Ok(_displaced) => {
                #[cfg(feature = "dev-log")]
                {
                    counter.accepted.fetch_add(1, Ordering::Relaxed);
                    if let Some((at, (previous, _))) = _displaced {
                        self.traffic.counter(&previous).replaced(at.elapsed());
                    }
                }
                Ok(())
            }
            Err(closed) => {
                let report = closed.into_inner();
                #[cfg(feature = "dev-log")]
                let report = {
                    counter.closed.fetch_add(1, Ordering::Relaxed);
                    report.1
                };
                Err(mpsc::TrySendError::Disconnected(report))
            }
        }
    }
}

pub(crate) fn capture_health_channel() -> (CaptureHealthSender, CaptureHealthReceiver) {
    let send = Arc::new(concurrent_queue::ConcurrentQueue::bounded(MAX_CAPTURE_HEALTH));
    let receive = Arc::clone(&send);
    #[cfg(feature = "dev-log")]
    let traffic = Arc::new(HealthTraffic { capacity: MAX_CAPTURE_HEALTH,
        traffic: Default::default() });
    let receive = CaptureHealthReceiver(receive, #[cfg(feature = "dev-log")] traffic.clone());
    (CaptureHealthSender { send, #[cfg(feature = "dev-log")] traffic }, receive)
}

#[derive(Default)]
struct CaptureHealth {
    incoming: Option<CaptureHealthReceiver>,
    ordinary: VecDeque<HealthRecord>,
    paused: BTreeMap<SessionTimeUs, BTreeMap<HealthKind, u64>>,
    reported_counts: BTreeMap<HealthKind, u64>,
}

impl CaptureHealth {
    fn receive(&mut self) {
        if let Some(input) = &self.incoming {
            for (record, pause) in input.try_iter() {
                if let Some(start) = pause {
                    add_count(self.paused.entry(start).or_default(), record.kind, 1);
                    add_count(&mut self.reported_counts, record.kind, 1);
                } else {
                    // Independent producers can enqueue in a different order from detection.
                    let at = self.ordinary.partition_point(|old| old.detected <= record.detected);
                    self.ordinary.insert(at, record);
                }
            }
        }
    }

    fn write_through(&mut self, journal: &mut JournalFile, through: Option<SessionTimeUs>) -> Result<(), JournalError> {
        while self.ordinary.front().is_some_and(|record| through.is_none_or(|at| record.detected <= at)) {
            if let Some(record) = self.ordinary.pop_front() { journal.final_row(FinalRow::Health(record))?; }
        }
        Ok(())
    }

    fn resume_counts(&mut self, journal: &JournalFile, row: &mut Box<[u8]>) -> Result<(), JournalError> {
        if self.paused.is_empty() { return Ok(()); }
        let mut value: Value = serde_json::from_slice(row).map_err(|e| journal.error(JournalStep::Encode, Some(e.into())))?;
        if value["kind"] != "resume" { return Ok(()); }
        let Some(start) = value["paused_start_t_us"].as_i64() else { return Ok(()); };
        if let Some(counts) = self.paused.remove(&SessionTimeUs(start)) {
            let field = &mut value["suppressed_health"];
            let mut merged: BTreeMap<HealthKind, u64> = serde_json::from_value(field.take())
                .map_err(|e| journal.error(JournalStep::Encode, Some(e.into())))?;
            for (kind, count) in counts { add_count(&mut merged, kind, count); }
            *field = serde_json::to_value(merged).map_err(|e| journal.error(JournalStep::Encode, Some(e.into())))?;
            *row = serde_json::to_vec(&value).map_err(|e| journal.error(JournalStep::Encode, Some(e.into())))?.into_boxed_slice();
        }
        Ok(())
    }

    fn finish(&mut self, journal: &mut JournalFile) -> Result<(), JournalError> {
        // Close before the last intake. Already accepted reports remain readable.
        if let Some(input) = &self.incoming { input.0.close(); }
        self.receive();
        self.write_through(journal, None)?;
        for (start, counts) in std::mem::take(&mut self.paused) {
            journal.append_row(start, serde_json::json!({
                "kind": RowKind::health(journal.stream), "health": HealthKind::PausedSummary, "counts": counts,
            }))?;
            journal.counts.count_health();
        }
        for (kind, count) in std::mem::take(&mut self.reported_counts) {
            add_count(&mut journal.summary.paused_health, kind, count);
        }
        Ok(())
    }
}

/// A row written after its stream's ingress closed (§6.1): a context health
/// condition, or the input blind interval of an input activity loss.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FinalRow {
    Health(HealthRecord),
    Blind(InputBlind),
}

/// Gap rows are written in ascending first loss time.
fn gap_order(loss: &OrdinaryLoss) -> (SessionTimeUs, SessionTimeUs) {
    (loss.range.first_t_us, loss.range.last_t_us)
}

/// Pending ledger entries never merge across keys.
type LedgerKey = (LossReason, Option<LossProducer>);

fn add_count<K: Ord>(totals: &mut BTreeMap<K, u64>, key: K, count: u64) {
    let total = totals.entry(key).or_default();
    *total = total.saturating_add(count);
}

struct QueuedRow {
    receipt: SessionTimeUs,
    object: Box<[u8]>,
    tally: RowTally,
}


type JournalCorrection = Box<dyn FnOnce(JournalFile) -> Result<JournalFile, JournalError> + Send>;

/// Allocation identity distinguishes simultaneous operations. The receipt is
/// used only to release written links after their ordered prefix is complete.
pub(crate) type EventKey = Arc<SessionTimeUs>;
pub(crate) type EventLinks = Vec<EventKey>;
#[derive(Default)]
pub(crate) struct EventRefs(BTreeMap<usize, (EventKey, SessionTimeUs, Option<EventRef>)>);

impl EventRefs {
    pub(crate) fn take(&mut self, key: &EventKey) -> Option<EventRef> {
        self.0.remove(&(Arc::as_ptr(key) as usize)).and_then(|(_, _, event)| event)
    }

    fn written(&mut self, key: EventKey, event: EventRef) {
        let at = *key;
        self.0.entry(Arc::as_ptr(&key) as usize).or_insert((key, at, None)).2 = Some(event);
    }

    // A scroll burst reserves Next and Settled when it ends. Retain the
    // matching link through that later registration in either arrival order.
    pub(crate) fn registered(&mut self, key: &EventKey, at: SessionTimeUs) {
        if at > **key {
            self.0.entry(Arc::as_ptr(key) as usize).or_insert_with(|| (key.clone(), at, None)).1 = at;
        }
    }

    pub(crate) fn sweep(&mut self, before: SessionTimeUs) {
        self.0.retain(|_, (_, at, _)| *at >= before);
    }
}

enum Entry {
    Data(QueuedRow, Vec<OrdinaryLoss>, Option<EventLinks>),
    Boundary(SessionTimeUs, Vec<OrdinaryLoss>, Vec<QueuedRow>),
    Gaps(SessionTimeUs, Vec<OrdinaryLoss>),
    Health(SessionTimeUs, Vec<OrdinaryLoss>, Box<[u8]>),
    Flush(Flush, SessionTimeUs, Vec<OrdinaryLoss>, Option<Box<dyn FnOnce() + Send>>),
    InputMinute(SessionTimeUs, Vec<InputRange>),
    CorrectStills(JournalCorrection),
}

impl Entry {
    /// The step a disconnected writer fails for this entry.
    fn step(&self) -> JournalStep {
        match self {
            Self::Flush(kind, ..) => kind.step(),
            Self::CorrectStills(_) => JournalStep::Rewrite,
            _ => JournalStep::Append,
        }
    }
}

struct QueuedEntry {
    entry: Entry,
}

#[derive(Default)]
struct IngressTotals {
    offered: u64,
    suppressed: BTreeMap<SuppressionClass, u64>,
    sensitive: BTreeMap<LossReason, DroppedTotal>,
    paused_health: BTreeMap<HealthKind, u64>,
}

/// The single reserved message an ingress sends when it closes.
struct IngressTail {
    correction: Option<(Vec<InputRange>, Option<Instant>)>,
    admission: Option<SessionTimeUs>,
    pending: Vec<OrdinaryLoss>,
    unreported_paused_health: BTreeMap<HealthKind, u64>,
    totals: IngressTotals,
}

/// Only the logical stream's receipt-order stage owns this endpoint.
/// It does not expose Clone or any file access.
pub(crate) struct JournalIngress {
    correction: Option<(Vec<InputRange>, Option<Instant>)>,
    stream: StreamId,
    entries: fifo::Sender<QueuedEntry>,
    tail: SyncSender<IngressTail>,
    /// The latest receipt this ingress admitted: a queued or dropped row, or a ledger admission.
    last_admission: Option<SessionTimeUs>,
    ledger: BTreeMap<LedgerKey, OrdinaryLoss>,
    totals: IngressTotals,
    /// Health counted, not written, while the controller holds a pause.
    paused: Option<BTreeMap<HealthKind, u64>>,
    sealed: Option<SessionTimeUs>,
}

pub(crate) struct StillsCorrections(fifo::Sender<QueuedEntry>);
impl StillsCorrections {
    pub(crate) fn correct_stills(&self, apply: impl FnOnce(JournalFile) -> Result<JournalFile, JournalError> + Send + 'static)
        -> Result<(), JournalError> {
        self.0.send_or_return(QueuedEntry { entry: Entry::CorrectStills(Box::new(apply)) }, |_| ())
            .map(|_| ()).map_err(|_| JournalError { stream: StreamId::Stills, step: JournalStep::Rewrite, source: None })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct InputRange {
    pub keys_only: bool,
    pub epoch: crate::protocol::AdmissionEpoch,
    pub start: SessionTimeUs,
    pub end: SessionTimeUs,
}

// Each Input or Context writer owns its unpublished suffix. The stream sequence
// and EventKey are resolved at admission, independently of physical writes.
#[derive(Default)]
struct InputMinute {
    rows: VecDeque<(SessionTimeUs, Box<[u8]>, bool)>,
    presses: BTreeMap<crate::capture::input::HeldIdentity, bool>,
    last: Option<SessionTimeUs>,
    last_data: Option<SessionTimeUs>,
}

impl InputMinute {
    fn remove_payload(&mut self, row: &mut Value, at: SessionTimeUs, ranges: &[InputRange]) -> bool {
        let Some(name) = row["kind"].as_str() else { return false };
        if matches!(name, "redacted" | "deleted") { return true; }
        let kind = RowKind::parse(name);
        if matches!(kind, RowKind::Gap | RowKind::InputHealth | RowKind::Blind
            | RowKind::SuppressedInterval | RowKind::InputSourceLoss | RowKind::Discontinuity) {
            if kind == RowKind::Discontinuity { self.presses.clear(); }
            return false;
        }
        let keyboard = matches!(kind, RowKind::KeyDown | RowKind::KeyUp) || name == "text_commit";
        let removed = ranges.iter().take_while(|range| range.start <= at)
            .any(|range| at < range.end && (!range.keys_only || keyboard)
                && row["admission_epoch"].as_u64() == Some(range.epoch.0));
        match kind {
            RowKind::KeyDown | RowKind::PointerDown if row["synthetic"] == true
                || row.get("repeat").is_none_or(|repeat| *repeat == false) => {
                if let Some(key) = kind.press_identity(row) {
                    self.presses.insert(key, removed);
                }
            }
            RowKind::KeyUp | RowKind::PointerUp if row["press_unavailable"] != true => {
                if let Some(key) = kind.press_identity(row)
                    && crate::capture::input::unique_held(self.presses.keys(), key)
                        .and_then(|id| self.presses.remove(&id)) == Some(true)
                    && !removed && row["synthetic"] != true {
                    row["press_unavailable"] = Value::Bool(true);
                }
            }
            _ => {}
        }
        removed
    }
}

impl JournalIngress {
    pub(crate) fn input_minute(&mut self, before: SessionTimeUs, ranges: Vec<InputRange>) -> Result<(), JournalError> {
        self.queue(Entry::InputMinute(before, ranges))
    }

    pub(crate) fn revoke_input(&mut self, ranges: Vec<InputRange>, deadline: Option<Instant>) {
        debug_assert!(matches!(self.stream, StreamId::Input | StreamId::Context));
        self.correction = Some((ranges, deadline));
    }

    pub(crate) fn corrections(&self) -> StillsCorrections { StillsCorrections(self.entries.clone()) }

    pub(crate) fn try_submit(&mut self, receipt: SessionTimeUs, value: Value) -> Result<(), JournalError> {
        self.submit(receipt, value, None)
    }

    pub(crate) fn submit(&mut self, receipt: SessionTimeUs, value: Value, identities: Option<EventLinks>) -> Result<(), JournalError> {
        self.totals.offered = self.totals.offered.saturating_add(1);
        let row = self.prepare(receipt, value)?;
        self.queue_with_gaps(receipt, |gaps| Entry::Data(row, gaps, identities))
    }

    fn queue(&mut self, entry: Entry) -> Result<(), JournalError> {
        let step = entry.step();
        self.entries.send_or_return(QueuedEntry { entry }, |_| ())
            .map(|_| ()).map_err(|_| self.error(step, None))
    }

    /// Pending gaps precede the batch unless the stream is paused; then they
    /// wait until after the resume rows (gate 4).
    pub(crate) fn submit_boundary(
        &mut self, receipt: SessionTimeUs, rows: impl IntoIterator<Item = Value>,
    ) -> Result<(), JournalError> {
        let mut encoded = Vec::new();
        let mut bytes = 0;
        for value in rows {
            let row = self.prepare(receipt, value)?;
            if encoded.len() == MAX_BOUNDARY_ROWS || row.object.len() > MAX_BOUNDARY_BYTES - bytes {
                return Err(self.error(JournalStep::Encode, None));
            }
            bytes += row.object.len();
            encoded.push(row);
        }
        if encoded.is_empty() { return Ok(()); }
        self.totals.offered = self.totals.offered.saturating_add(encoded.len() as u64);
        self.queue_with_gaps(receipt, |gaps| Entry::Boundary(receipt, gaps, encoded))
    }

    /// Write one health condition in reserved capacity, or count it while
    /// paused (PRIV-2). The receipt is the detection receipt, raised to the
    /// stream's last receipt so journal order is preserved.
    pub(crate) fn submit_health(&mut self, health: HealthRecord) -> Result<(), JournalError> {
        health.devlog(if self.paused.is_some() { "counted while paused" } else { "submitted" });
        if let Some(paused) = &mut self.paused {
            add_count(paused, health.kind, 1);
            return Ok(());
        }
        let receipt = self.last_admission.map_or(health.detected, |last| last.max(health.detected));
        let row = self.encode(receipt, health.row(self.stream))?;
        self.queue_with_gaps(receipt, |gaps| Entry::Health(receipt, gaps, row))
    }

    /// Account a policy suppression. Suppressions have no times.
    pub(crate) fn record_suppressed(&mut self, class: SuppressionClass, count: u64) {
        if count == 0 { return; }
        self.totals.offered = self.totals.offered.saturating_add(count);
        add_count(&mut self.totals.suppressed, class, count);
    }

    /// Record typed loss evidence. An ordinary loss keeps its original range
    /// while its gap row joins the stream at a nondecreasing admission receipt.
    /// A sensitive loss is only counted.
    pub(crate) fn record_loss(&mut self, evidence: LossEvidence, admitted: SessionTimeUs) -> Result<(), JournalError> {
        if let Some(count) = evidence.count.known() {
            self.totals.offered = self.totals.offered.saturating_add(count);
        }
        match evidence.scope {
            LossScope::Sensitive => {
                let total = self.totals.sensitive.entry(evidence.reason).or_default();
                match evidence.count.known() {
                    Some(count) => total.sensitive_items = total.sensitive_items.saturating_add(count),
                    None => total.sensitive_unknown = total.sensitive_unknown.saturating_add(1),
                }
                Ok(())
            }
            LossScope::Ordinary(range) => {
                let loss = OrdinaryLoss { reason: evidence.reason, producer: evidence.producer, count: evidence.count, range };
                if !loss.record().is_valid(admitted) {
                    return Err(self.error(JournalStep::Order, None));
                }
                self.ledger_add(loss, admitted)
            }
        }
    }

    fn ledger_add(&mut self, loss: OrdinaryLoss, admitted: SessionTimeUs) -> Result<(), JournalError> {
        self.check_order(admitted)?;
        self.ledger.entry((loss.reason, loss.producer))
            .and_modify(|pending| pending.merge(loss))
            .or_insert(loss);
        self.last_admission = Some(admitted);
        Ok(())
    }

    fn take_gaps(&mut self, admission: SessionTimeUs) -> Result<Vec<OrdinaryLoss>, JournalError> {
        if self.paused.is_some() || self.ledger.is_empty() { return Ok(Vec::new()); }
        self.check_order(admission)?;
        let mut gaps: Vec<_> = std::mem::take(&mut self.ledger).into_values().collect();
        gaps.sort_by_key(gap_order);
        self.last_admission = Some(admission);
        Ok(gaps)
    }

    fn queue_with_gaps(&mut self, admission: SessionTimeUs,
        packet: impl FnOnce(Vec<OrdinaryLoss>) -> Entry) -> Result<(), JournalError> {
        let gaps = self.take_gaps(admission)?;
        self.queue(packet(gaps))
    }

    pub(crate) fn append_pending(&mut self, file: &mut JournalFile, at: SessionTimeUs) -> Result<(), JournalError> {
        for gap in self.take_gaps(at)? { file.gap(at, gap)?; }
        Ok(())
    }

    pub(crate) fn append_still(&mut self, file: &mut JournalFile, at: SessionTimeUs, value: Value) -> Result<(), JournalError> {
        self.totals.offered = self.totals.offered.saturating_add(1);
        let row = self.prepare(at, value)?;
        self.append_pending(file, at)?;
        file.data(at, &row.object, &row.tally)
    }

    fn prepare(&mut self, receipt: SessionTimeUs, value: Value) -> Result<QueuedRow, JournalError> {
        let tally = RowTally::of(&value);
        let object = self.encode(receipt, value)?;
        Ok(QueuedRow { receipt, object, tally })
    }

    fn encode(&mut self, receipt: SessionTimeUs, mut value: Value) -> Result<Box<[u8]>, JournalError> {
        self.check_order(receipt)?;
        value.as_object_mut().ok_or_else(|| self.error(JournalStep::Encode, None))?.remove("seq");
        stamp_receipt(&mut value, receipt).map_err(|err| self.error(JournalStep::Encode, Some(err.into())))?;
        let mut row = RowBytes(Vec::new());
        serde_json::to_writer(&mut row, &value)
            .map_err(|err| self.error(JournalStep::Encode, Some(err.into())))?;
        self.last_admission = Some(receipt);
        Ok(row.0.into_boxed_slice())
    }


    pub(crate) fn offer_gap(&mut self, admission: SessionTimeUs) -> Result<(), JournalError> {
        if self.paused.is_some() || self.ledger.is_empty() { return Ok(()); }
        self.queue_with_gaps(admission, |gaps| Entry::Gaps(admission, gaps))
    }

    /// The controller's pause holds from here: pending and later losses wait
    /// for the resume rows, and health conditions are counted instead of written.
    pub(crate) fn pause(&mut self) {
        self.paused.get_or_insert_with(BTreeMap::new);
    }

    /// Take the health counts of the current pause for its resume row.
    /// The stream stays paused until `resume`.
    pub(crate) fn take_paused_health(&mut self) -> BTreeMap<HealthKind, u64> {
        let counts = self.paused.as_mut().map(std::mem::take).unwrap_or_default();
        for (kind, count) in &counts {
            add_count(&mut self.totals.paused_health, *kind, *count);
        }
        counts
    }

    /// Called after the resume rows: losses noticed during the pause follow them.
    pub(crate) fn resume(&mut self) {
        self.paused = None;
    }

    /// Close the ingress at its closing boundary. Pending entries are then
    /// admitted at the cutoff, before the stream's final health rows.
    pub(crate) fn seal(mut self, cutoff: SessionTimeUs) -> Result<(), JournalError> {
        self.check_order(cutoff)?;
        self.sealed = Some(cutoff);
        Ok(())
    }

    pub(crate) fn request_flush(&mut self, kind: Flush, admission: SessionTimeUs)
        -> Result<(), JournalError> {
        self.queue_with_gaps(admission, |gaps| Entry::Flush(kind, admission, gaps, None))
    }

    /// The Context writer reports this pause only after its own OS flush succeeds.
    pub(crate) fn request_pause_flush(&mut self, admission: SessionTimeUs,
        finished: impl FnOnce() + Send + 'static) -> Result<(), JournalError> {
        self.queue_with_gaps(admission, |gaps| Entry::Flush(Flush::Os, admission, gaps, Some(Box::new(finished))))
    }

    /// Queue the rewrite in append order. The writer reports any failure through its usual owner.
    #[cfg(test)]
    pub(crate) fn correct_stills(&mut self, apply: impl FnOnce(JournalFile)
        -> Result<JournalFile, JournalError> + Send + 'static) -> Result<(), JournalError> {
        self.queue(Entry::CorrectStills(Box::new(apply)))
    }

    /// Admissions are nondecreasing.
    fn check_order(&self, at: SessionTimeUs) -> Result<(), JournalError> {
        if self.last_admission.is_some_and(|last| at < last) {
            return Err(self.error(JournalStep::Order, None));
        }
        Ok(())
    }

    fn error(&self, step: JournalStep, source: Option<io::Error>) -> JournalError {
        JournalError { stream: self.stream, step, source }
    }
}

impl Drop for JournalIngress {
    fn drop(&mut self) {
        // Reserved, single-use slot. The receiver observes channel
        // disconnection only after all accepted entries and this final tail.
        let admission = match (self.sealed, self.last_admission) {
            (Some(sealed), Some(last)) => Some(sealed.max(last)),
            (sealed, last) => sealed.or(last),
        };
        let unreported_paused_health = self.take_paused_health();
        let tail = IngressTail {
            correction: self.correction.take(),
            admission, pending: self.ledger.values().copied().collect(), unreported_paused_health,
            totals: std::mem::take(&mut self.totals),
        };
        let _ = self.tail.try_send(tail);
    }
}

struct RowBytes(Vec<u8>);

impl Write for RowBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_ROW_BYTES - self.0.len() {
            return Err(technical_error(io::ErrorKind::InvalidData, "Journal row exceeds its byte limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct JournalOwner {
    stream: StreamId,
    final_rows: Option<fifo::Sender<Vec<FinalRow>>>,
    result: Receiver<Result<StreamSummary, JournalError>>,
}

enum StreamPoll {
    Pending(Option<Instant>),
    Finished,
}

type StillPoll = Box<dyn FnMut(&mut JournalFile, &mut EventRefs) -> bool + Send>;
type StreamStep = Box<dyn FnMut(bool, &mut EventRefs, &mut Option<StillPoll>) -> StreamPoll + Send>;

#[derive(Default)]
pub(crate) struct JournalGroup {
    pub(crate) wake: Arc<fifo::Wake>,
    streams: Vec<StreamStep>,
    still_rows: Option<StillPoll>,
    pub(crate) events: EventRefs,
    rotation: Option<fifo::Receiver<()>>,
}

impl JournalGroup {
    pub(crate) fn add_still_rows(&mut self, poll: impl FnMut(&mut JournalFile, &mut EventRefs) -> bool + Send + 'static) {
        self.still_rows = Some(Box::new(poll));
    }

    pub(crate) fn connect_rotation(&mut self) -> fifo::Sender<()> {
        let (send, receive) = fifo::channel_with_capacity(self.wake.clone(), 1);
        self.rotation = Some(receive);
        send
    }

    pub(crate) fn service(&mut self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let rotated = self.rotation.as_mut().is_some_and(|input| input.try_recv().is_ok());
        self.streams.retain_mut(|step| {
            let StreamPoll::Pending(deadline) = step(rotated, &mut self.events, &mut self.still_rows) else { return false; };
            if let Some(deadline) = deadline {
                next = Some(next.map_or(deadline, |previous| previous.min(deadline)));
            }
            true
        });
        next
    }

    pub(crate) fn finish(mut self) {
        self.wake.bind();
        loop {
            self.wake.take();
            let deadline = self.service();
            if self.streams.is_empty() { break; }
            self.wake.wait(deadline);
        }
    }

    pub(crate) fn add(
        &mut self, stream: StreamId, path: PathBuf, on_failure: impl FnOnce(&JournalError) + Send + 'static,
    ) -> (JournalIngress, JournalOwner) {
        self.add_with_health(stream, path, on_failure, |_| {}, None)
    }

    /// The evidence FIFO carries records and prefix requests in one admission order.
    pub(crate) fn add_source(&mut self, path: PathBuf,
        mut consume: impl FnMut(&mut JournalFile) -> Result<bool, JournalError> + Send + 'static,
        on_failure: impl FnOnce(&JournalError) + Send + 'static,
    ) -> Receiver<Result<StreamSummary, JournalError>> {
        let (done, result) = mpsc::sync_channel(1);
        let mut path = Some(path);
        let mut file = None;
        let mut on_failure = Some(on_failure);
        let mut disk = Instant::now();
        let mut buffered = disk;
        self.streams.push(Box::new(move |_, _, _| {
            let step = (|| {
                if let Some(path) = path.take() { file = Some(JournalFile::create(StreamId::Context, path)?); }
                let writer = file.as_mut().expect("active evidence journal");
                let prior_buffered = writer.summary.buffered_flushes;
                let prior_disk = writer.summary.os_flushes;
                if !consume(writer)? {
                    return file.take().expect("closed evidence journal").finish().map(Some);
                }
                if writer.summary.buffered_flushes != prior_buffered { buffered = Instant::now(); }
                if writer.summary.os_flushes != prior_disk { disk = buffered; }
                writer.service_deadlines(&mut buffered, &mut disk, None)?;
                Ok(None)
            })();
            if matches!(step, Ok(None)) {
                return StreamPoll::Pending(Some((buffered + BUFFER_INTERVAL).min(disk + DISK_INTERVAL)));
            }
            if let Err(error) = &step {
                on_failure.take().expect("single evidence failure")(error);
                if let Some(file) = file.take() { file.abandon_buffer(); }
            }
            let _ = done.try_send(step.map(|summary| summary.expect("closed evidence journal")));
            StreamPoll::Finished
        }));
        result
    }

    pub(crate) fn add_context(&mut self, path: PathBuf, receive: CaptureHealthReceiver,
        on_failure: impl FnOnce(&JournalError) + Send + 'static,
    ) -> (JournalIngress, JournalOwner) {
        self.add_with_health(StreamId::Context, path, on_failure, |_| {}, Some(receive))
    }

    fn add_with_health(&mut self, stream: StreamId, path: PathBuf,
        on_failure: impl FnOnce(&JournalError) + Send + 'static, mut observe: impl FnMut(&mut JournalFile) + Send + 'static,
        incoming: Option<CaptureHealthReceiver>,
    ) -> (JournalIngress, JournalOwner) {
        let mut health = CaptureHealth { incoming, ..Default::default() };
        let (entries, mut pending) = fifo::channel_with_capacity(self.wake.clone(), JOURNAL_CAPACITY);
        #[cfg(feature = "dev-log")]
        if stream != StreamId::Input {
            entries.classify(&["Data", "Boundary", "Gaps", "Health", "Flush", "CorrectStills"], |queued: &QueuedEntry| match &queued.entry {
                Entry::Data(..) => 0, Entry::Boundary(..) => 1, Entry::Gaps(..) => 2,
                Entry::Health(..) => 3, Entry::Flush(..) | Entry::InputMinute(..) => 4, Entry::CorrectStills(_) => 5,
            });
        }
        let (tail, closed) = mpsc::sync_channel::<IngressTail>(1);
        let (final_rows, mut finals) = fifo::channel::<Vec<FinalRow>>(self.wake.clone());
        let final_rows = matches!(stream, StreamId::Context | StreamId::Input).then_some(final_rows);
        let (done, result) = mpsc::sync_channel(1);
        let mut path = Some(path);
        let mut file = None;
        let mut buffered = Instant::now();
        let mut disk = buffered;
        let mut awaiting_finals = false;
        let mut on_failure = Some(on_failure);
        self.streams.push(Box::new(move |rotated, events, still_rows| {
            let step = (|| -> Result<StreamPoll, JournalError> {
                if let Some(path) = path.take() {
                    let mut journal = JournalFile::create(stream, path)?;
                    // The native evidence writer uses add_source and stays directly readable.
                    if stream == StreamId::Context { journal.begin_context_minute(); }
                    file = Some(journal);
                }
                if !awaiting_finals {
                    // Corrections already queued belong before the next append.
                    if stream == StreamId::Stills && pending.is_empty() && let Some(poll) = still_rows.as_mut() {
                        let writer = file.as_mut().expect("active Stills journal");
                        let prior = writer.summary.os_flushes;
                        if !poll(writer, events) { *still_rows = None; }
                        if prior != writer.summary.os_flushes {
                            disk = Instant::now();
                            buffered = disk;
                        }
                    }
                    let mut remaining = pending.depth();
                    loop {
                        let journal = file.as_mut().expect("active journal");
                        match journal.service_entry(events, &mut health, &mut pending, &mut buffered, &mut disk)? {
                            Service::Progress => (),
                            Service::Correct(apply) => {
                                file = Some(apply(file.take().expect("active Stills journal"))?);
                            }
                            Service::Idle if !rotated => {
                                let timer = (buffered + BUFFER_INTERVAL).min(disk + DISK_INTERVAL);
                                return Ok(StreamPoll::Pending(Some(timer)));
                            }
                            Service::Idle => (),
                            Service::Closed => {
                                let mut tail = closed.try_recv().map_err(|_| journal.error(JournalStep::Close, None))?;
                                let cutoff = tail.admission;
                                let correction = tail.correction.take();
                                journal.close(tail)?;
                                // Stop can seal a later prefix than the last data row.
                                if let Some(through) = cutoff {
                                    health.receive();
                                    health.write_through(journal, Some(through))?;
                                }
                                if journal.input.is_some() {
                                    let (mut cuts, deadline) = correction.unwrap_or_default();
                                    journal.write_input(None, &mut cuts, deadline)?;
                                }
                                journal.flush(Flush::Os)?;
                                awaiting_finals = true;
                                break;
                            }
                        }
                        if !rotated { return Ok(StreamPoll::Pending(Some(Instant::now()))); }
                        remaining = remaining.saturating_sub(1);
                        if remaining == 0 {
                            let journal = file.as_mut().expect("active journal");
                            journal.flush_prefix(Flush::Os, Some(&mut health))?;
                            disk = Instant::now();
                            buffered = disk;
                            return Ok(StreamPoll::Pending(Some(disk)));
                        }
                    }
                }
                let journal = file.as_mut().expect("active journal");
                let rows = match finals.try_recv() {
                    Ok(rows) => rows,
                    Err(_) if !finals.is_closed() || !finals.is_empty() => return Ok(StreamPoll::Pending(None)),
                    Err(_) => Vec::new(),
                };
                let synced_rows = journal.written_rows();
                if health.incoming.is_some() { health.finish(journal)?; }
                for row in rows { journal.final_row(row)?; }
                if journal.written_rows() != synced_rows { journal.flush(Flush::Os)?; }
                Ok(StreamPoll::Finished)
            })();
            if step.is_ok() && let Some(writer) = file.as_mut() { observe(writer); }
            match step {
                Ok(wait @ StreamPoll::Pending(_)) => wait,
                outcome => {
                    if outcome.is_err() && let Some(input) = &health.incoming {
                        input.0.close();
                    }
                    #[cfg(feature = "dev-log")]
                    crate::devlog::batch(|batch| {
                        if stream == StreamId::Input {
                            crate::devlog::devlog!(batch; "journal", "stream={stream:?} finals={:?}", finals.counts());
                        } else {
                            crate::devlog::devlog!(batch; "journal", "stream={stream:?} transport={:?} finals={:?}", pending.counts(), finals.counts());
                        }
                        if let Some(incoming) = &health.incoming { incoming.1.report(batch); }
                        for op in pending.operation_counts() {
                            crate::devlog::devlog!(batch; "fifo", "journal={stream:?} operation={op:?}");
                        }
                    });
                    if stream == StreamId::Stills { *still_rows = None; }
                    let result = outcome.map(|_| file.as_ref().expect("finished journal").summary());
                    if let Err(error) = &result {
                        on_failure.take().expect("single journal failure")(error);
                    }
                    if let Some(file) = file.take() { file.abandon_buffer(); }
                    let _ = done.try_send(result);
                    StreamPoll::Finished
                }
            }
        }));
        let ingress = JournalIngress {
            stream, entries, tail,
            last_admission: None, ledger: BTreeMap::new(), totals: IngressTotals::default(),
            paused: None, sealed: None, correction: None,
        };
        (ingress, JournalOwner { stream, final_rows, result })
    }

}

impl JournalOwner {
    #[cfg(test)]
    pub(crate) fn spawn(stream: StreamId, path: PathBuf,
        on_failure: impl FnOnce(&JournalError) + Send + 'static) -> Result<(JournalIngress, Self), JournalError> {
        let mut group = JournalGroup::default();
        let pair = group.add(stream, path, on_failure);
        std::thread::Builder::new().spawn(crate::devlog::inherit(move || group.finish()))
            .map_err(|source| JournalError { stream, step: JournalStep::Start, source: Some(source) })?;
        Ok(pair)
    }

    pub(crate) fn finish(self) -> Result<StreamSummary, JournalError> {
        self.finish_with(Vec::new())
    }

    /// Close the stream after its final rows; only Context and Input take them.
    pub(crate) fn finish_with(self, rows: Vec<FinalRow>) -> Result<StreamSummary, JournalError> {
        let Self { stream, final_rows, result } = self;
        if let Some(send) = &final_rows && !rows.is_empty() {
            // If the stream has failed, report once to the UI.
            send.send(rows);
        }
        drop(final_rows);
        let summary = result.recv().map_err(|_| JournalError { stream, step: JournalStep::Close, source: None })??;
        Ok(summary)
    }
}

pub(crate) struct JournalFile {
    input: Option<Box<InputMinute>>,
    #[cfg(feature = "dev-log")] appended_bytes: u64,
    synced_rows: Option<u64>,
    rewrite_version: u64,
    stream: StreamId,
    path: PathBuf,
    file: BufWriter<File>,
    /// The totals other than the row counts, which `counts` keeps.
    summary: StreamSummary,
    counts: RowCounts,
}

enum Service {
    Progress,
    Idle,
    Closed,
    Correct(JournalCorrection),
}

/// A complete read-visible prefix, not a disk-durability or delivery receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadablePrefix {
    pub rows: u64,
    pub bytes: u64,
}

/// Remove both surviving Stills references from a set of deletion candidates.
pub(crate) fn exclude_still_references(path: &Path, prefix: ReadablePrefix,
    candidates: &mut std::collections::HashSet<String>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    let mut rows = super::revocation::rows::Rows::prefix(path, prefix.rows, prefix.bytes)?;
    while let Some(row) = rows.next(check)? {
        if row["kind"] == "still" && !row["file"].is_string() {
            return Err(super::revocation::rows::invalid());
        }
        for field in ["file", "seen_file"] {
            if row[field].is_null() { continue; }
            let file = row[field].as_str().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
            if !matches!(super::ArtifactKind::from_journal_file(file), Some(super::ArtifactKind::StillImage(_))) {
                return Err(super::revocation::rows::invalid());
            }
            candidates.remove(file);
        }
    }
    Ok(())
}

impl JournalFile {
    pub(crate) fn create(stream: StreamId, path: PathBuf) -> Result<Self, JournalError> {
        let file = File::create_new(&path)
            .map_err(|source| JournalError { stream, step: JournalStep::Create, source: Some(source) })?;
        Ok(Self { input: (stream == StreamId::Input).then(Box::default), #[cfg(feature = "dev-log")] appended_bytes: 0, synced_rows: None, rewrite_version: 0, stream, path, file: BufWriter::new(file),
            summary: StreamSummary::default(), counts: RowCounts::default() })
    }

    pub(crate) fn commit_settled(&mut self) {
        self.summary.settled_through = self.summary.rows;
    }
    pub(crate) fn rewrite_version(&self) -> u64 { self.rewrite_version }

    /// The frames merge is itself the file owner: no second queue may detach
    /// a received media operation from the rows it writes.
    pub(crate) fn append_native_evidence(&mut self, value: &Value) -> Result<(), JournalError> {
        let bytes = serde_json::to_vec(value).map_err(|e| self.error(JournalStep::Encode, Some(e.into())))?;
        self.append(None, &bytes)?;
        self.summary.data_rows += 1;
        self.summary.offered = self.summary.offered.saturating_add(1);
        self.counts.count_row(&RowTally::of(value));
        Ok(())
    }

    pub(crate) fn append_verified(&mut self, receipt: SessionTimeUs, value: &mut Value) -> Result<(), JournalError> {
        let tally = RowTally::of(&value);
        value.as_object_mut().ok_or_else(|| self.error(JournalStep::Encode, None))?.remove("seq");
        stamp_receipt(value, receipt).map_err(|error| self.error(JournalStep::Encode, Some(error.into())))?;
        let mut row = RowBytes(Vec::new());
        serde_json::to_writer(&mut row, &value).map_err(|error| self.error(JournalStep::Encode, Some(error.into())))?;
        self.data(receipt, &row.0, &tally)?;
        self.summary.offered = self.summary.offered.saturating_add(1);
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<StreamSummary, JournalError> {
        let result = self.flush(Flush::Os).map(|()| self.summary());
        let _ = self.file.into_parts();
        result
    }

    pub(crate) fn abandon_buffer(self) { let _ = self.file.into_parts(); }

    /// Called by the writer itself, after handling the rows it has received.
    /// Nothing still queued at another owner is certified by this boundary.
    pub(crate) fn written_rows(&self) -> u64 { self.summary.rows }

    #[cfg(feature = "dev-log")]
    pub(crate) fn appended_bytes(&self) -> u64 { self.appended_bytes }

    /// The last successful disk sync of this file, including periodic flushes.
    pub(crate) fn synced_rows(&self) -> Option<u64> { self.synced_rows }

    pub(crate) fn readable_prefix(&mut self) -> Result<ReadablePrefix, JournalError> {
        self.flush(Flush::Buffered)?;
        self.flushed_prefix()
    }

    pub(crate) fn flushed_prefix(&self) -> Result<ReadablePrefix, JournalError> {
        let bytes = self.file.get_ref().metadata()
            .map_err(|source| self.error(JournalStep::Read, Some(source)))?.len();
        Ok(ReadablePrefix { rows: self.summary.rows, bytes })
    }

    /// Consume the sole writer while transforming the CURRENT file. The old
    /// writer cannot append during replacement; failure is terminal for it.
    /// Media installation and old-mapping readiness are the caller's existing
    /// prerequisites. The transform keeps every sequence and receipt identity.
    pub(crate) fn rewrite(
        mut self, pending: &Path, mut transform: impl FnMut(&mut Value) -> io::Result<()>,
        check: &dyn Fn() -> io::Result<()>,
    ) -> Result<Self, JournalError> {
        let stream = self.stream;
        let error = |step, source| JournalError { stream, step, source: Some(source) };
        let prefix = match self.readable_prefix() {
            Ok(prefix) => prefix,
            Err(error) => { let _ = self.file.into_parts(); return Err(error); }
        };
        let original = self.summary();
        let Self { path, file, rewrite_version, .. } = self;
        // Already flushed successfully. into_parts never retries buffered IO.
        drop(file.into_parts());
        check().map_err(|source| error(JournalStep::Rewrite, source))?;
        let mut rows = super::revocation::rows::Rows::prefix(&path, prefix.rows, prefix.bytes)
            .map_err(|source| error(JournalStep::Read, source))?;
        let mut output = super::revocation::rows::Writer::create(pending)
            .map_err(|source| error(JournalStep::Rewrite, source))?;
        // Only a successful create_new gives this rewrite a file to clean up.
        let summary = (|| -> Result<StreamSummary, JournalError> {
            let mut tally = super::revocation::rows::SummaryTally::default();
            while let Some(mut row) = rows.next(check).map_err(|source| error(JournalStep::Read, source))? {
                let sequence = row.get("seq").cloned();
                let receipt = row.get("recv_t_us").cloned();
                transform(&mut row).map_err(|source| error(JournalStep::Rewrite, source))?;
                if row.get("seq") != sequence.as_ref() || row.get("recv_t_us") != receipt.as_ref() {
                    return Err(error(JournalStep::Rewrite, technical_error(io::ErrorKind::InvalidData,
                        "Journal correction changed a sequence or receipt")));
                }
                output.row(&row).map_err(|source| error(JournalStep::Rewrite, source))?;
                tally.record(stream, row).map_err(|source| error(JournalStep::Rewrite, source))?;
            }
            drop(rows);
            output.finish(check).map_err(|source| error(JournalStep::Rewrite, source))?;
            // Reuse the normal shared row tallies and retain ingress-only totals.
            let summary = tally.finish(original)
                .map_err(|source| error(JournalStep::Rewrite, source))?;
            crate::platform::windows::replace_manifest(pending, &path, check)
                .map_err(|source| error(JournalStep::Replace, source))?;
            Ok(summary)
        })().inspect_err(|_| {
            if stream == StreamId::Input { let _ = std::fs::remove_file(pending); }
        })?;
        let file = File::options().append(true).open(&path)
            .map_err(|source| error(JournalStep::Reopen, source))?;
        let counts = RowCounts::of(&summary);
        let rewrite_version = rewrite_version.checked_add(1).ok_or_else(|| error(JournalStep::Rewrite,
            technical_error(io::ErrorKind::InvalidData, "Journal rewrite version overflow")))?;
        Ok(Self { input: None, #[cfg(feature = "dev-log")] appended_bytes: 0, synced_rows: None, rewrite_version, stream, path, file: BufWriter::new(file), summary, counts })
    }

    // A timer or rotation carries no admission time. Keep later detections pending.
    fn flush_prefix(&mut self, kind: Flush, health: Option<&mut CaptureHealth>) -> Result<(), JournalError> {
        if let (Some(health), Some(through)) = (health, self.summary.last_receipt) {
            health.receive();
            health.write_through(self, Some(through))?;
        }
        self.flush(kind)
    }

    fn service_deadlines(&mut self, buffered: &mut Instant, disk: &mut Instant, health: Option<&mut CaptureHealth>)
        -> Result<(), JournalError> {
        let now = Instant::now();
        if now.duration_since(*disk) >= DISK_INTERVAL {
            self.flush_prefix(Flush::Os, health)?;
            *disk = Instant::now();
            *buffered = *disk;
        } else if now.duration_since(*buffered) >= BUFFER_INTERVAL {
            self.flush_prefix(Flush::Buffered, health)?;
            *buffered = Instant::now();
        }
        Ok(())
    }

    fn service_entry(&mut self, events: &mut EventRefs, health: &mut CaptureHealth, pending: &mut fifo::Receiver<QueuedEntry>, buffered: &mut Instant, disk: &mut Instant)
        -> Result<Service, JournalError> {
        self.service_deadlines(buffered, disk, Some(health))?;
        let Ok(QueuedEntry { entry }) = pending.try_recv() else {
            return Ok(if pending.is_drained() { Service::Closed } else { Service::Idle });
        };
        health.receive();
        match entry {
            Entry::Data(row, gaps, identities) => {
                for gap in gaps { self.gap(row.receipt, gap)?; }
                health.write_through(self, Some(row.receipt))?;
                if self.input.is_some() {
                    self.register_input(row.receipt, row.object, true)?;
                    self.summary.data_rows += 1;
                    if self.stream != StreamId::Context { self.counts.count_row(&row.tally); }
                } else {
                    self.data(row.receipt, &row.object, &row.tally)?;
                }
                if let Some(links) = identities {
                    let event = EventRef { stream: self.stream, seq: StreamSequence(self.summary.rows) };
                    #[cfg(feature = "dev-log")]
                    if !links.is_empty() {
                        crate::devlog::devlog!("still_link", "stage=input_registered recv_us={} input_seq={} operations={}",
                            row.receipt.0, self.summary.rows, links.len());
                    }
                    for key in links {
                        events.written(key, event);
                    }
                }
            }
            Entry::Boundary(receipt, gaps, rows) => {
                for gap in gaps { self.gap(receipt, gap)?; }
                health.write_through(self, Some(receipt))?;
                for mut row in rows {
                    health.resume_counts(self, &mut row.object)?;
                    self.data(receipt, &row.object, &row.tally)?;
                }
            }
            Entry::Gaps(admission, gaps) => {
                for gap in gaps {
                    self.gap(admission, gap)?;
                }
            }
            Entry::Health(receipt, gaps, row) => {
                for gap in gaps { self.gap(receipt, gap)?; }
                health.write_through(self, Some(receipt))?;
                self.append(Some(receipt), &row)?;
                self.counts.count_health();
            }
            Entry::Flush(kind, admission, gaps, finished) => {
                let result = gaps.into_iter().try_for_each(|gap| self.gap(admission, gap))
                    .and_then(|()| health.write_through(self, Some(admission)))
                    .and_then(|()| self.flush(kind));
                result?;
                if let Some(finished) = finished { finished(); }
                *buffered = Instant::now();
                if matches!(kind, Flush::Os) {
                    *disk = *buffered;
                }
            }
            Entry::InputMinute(before, mut cuts) => {
                self.write_input(Some(before), &mut cuts, None)?;
                self.flush(Flush::Buffered)?;
                *buffered = Instant::now();
            }
            Entry::CorrectStills(apply) => return Ok(Service::Correct(apply)),
        }
        Ok(Service::Progress)
    }

    /// The closed totals with the row counts.
    pub(crate) fn summary(&self) -> StreamSummary {
        let mut summary = self.summary.clone();
        self.counts.record_in(&mut summary);
        summary
    }

    /// Pending ledger entries precede the stream's final health rows.
    fn close(&mut self, closed: IngressTail) -> Result<(), JournalError> {
        let IngressTail { admission, mut pending, unreported_paused_health, totals, .. } = closed;
        if !pending.is_empty() {
            let admission = admission.ok_or_else(|| self.error(JournalStep::Order, None))?;
            pending.sort_by_key(gap_order);
            for gap in pending {
                self.gap(admission, gap)?;
            }
        }
        if !unreported_paused_health.is_empty() && let Some(receipt) = admission.or(self.summary.last_receipt) {
            self.append_row(receipt, serde_json::json!({
                "kind": RowKind::health(self.stream), "health": HealthKind::PausedSummary, "counts": unreported_paused_health,
            }))?;
            self.counts.count_health();
        }
        let IngressTotals { offered, suppressed, sensitive, paused_health } = totals;
        self.summary.offered = offered;
        self.summary.suppressed_by_class = suppressed;
        self.summary.paused_health = paused_health;
        for (reason, loss) in sensitive {
            let total = self.summary.dropped_by_reason.entry(reason).or_default();
            total.sensitive_items = total.sensitive_items.saturating_add(loss.sensitive_items);
            total.sensitive_unknown = total.sensitive_unknown.saturating_add(loss.sensitive_unknown);
        }
        Ok(())
    }

    fn data(&mut self, receipt: SessionTimeUs, object: &[u8], tally: &RowTally) -> Result<(), JournalError> {
        if self.input.is_some() {
            self.register_input(receipt, object.into(), true)?;
        } else {
            self.append(Some(receipt), object)?;
        }
        self.summary.data_rows += 1;
        self.summary.last_data_receipt = Some(receipt);
        if self.stream != StreamId::Context || self.input.is_none() { self.counts.count_row(tally); }
        Ok(())
    }

    fn final_row(&mut self, row: FinalRow) -> Result<(), JournalError> {
        match row {
            FinalRow::Health(record) => {
                self.append_row(record.detected, record.row(self.stream))?;
                self.counts.count_health();
            }
            FinalRow::Blind(blind) => {
                let row = BlindRow::new(blind.reason, blind.start_t_us, blind.end_t_us, &[]).value()
                    .map_err(|err| self.error(JournalStep::Encode, Some(err.into())))?;
                self.append_row(blind.end_t_us, row)?;
                self.counts.count_row(&RowTally::Blind);
            }
        }
        Ok(())
    }

    fn gap(&mut self, admission: SessionTimeUs, loss: OrdinaryLoss) -> Result<(), JournalError> {
        let record = loss.record();
        let mut row = serde_json::to_value(record).map_err(|err| self.error(JournalStep::Encode, Some(err.into())))?;
        row["kind"] = serde_json::json!("gap");
        self.append_row(admission, row)?;
        self.counts.count_gap(&record);
        if let Some(count) = record.count {
            self.summary.dropped = self.summary.dropped.saturating_add(count);
        }
        self.summary.gap_rows += 1;
        Ok(())
    }

    /// Append a writer-made row at `at`, raised to the last appended receipt.
    fn append_row(&mut self, at: SessionTimeUs, mut row: Value) -> Result<(), JournalError> {
        let receipt = self.summary.last_receipt.map_or(at, |last| last.max(at));
        stamp_receipt(&mut row, receipt).map_err(|err| self.error(JournalStep::Encode, Some(err.into())))?;
        let row = serde_json::to_vec(&row).map_err(|err| self.error(JournalStep::Encode, Some(err.into())))?;
        self.append(Some(receipt), &row)
    }

    // Keep the entire Context FIFO in receipt order, including rows before the first UIA result.
    fn begin_context_minute(&mut self) {
        self.input.get_or_insert_with(|| Box::new(InputMinute {
            last: self.summary.last_receipt, last_data: self.summary.last_data_receipt,
            ..Default::default()
        }));
    }

    fn register_input(&mut self, at: SessionTimeUs, bytes: Box<[u8]>, data: bool) -> Result<(), JournalError> {
        if self.summary.last_receipt.is_some_and(|last| at < last) {
            return Err(self.error(JournalStep::Order, None));
        }
        self.summary.rows = self.summary.rows.checked_add(1).ok_or_else(|| self.error(JournalStep::Append, None))?;
        self.summary.last_receipt = Some(at);
        self.input.as_mut().expect("minute buffer").rows.push_back((at, bytes, data));
        Ok(())
    }

    // Only the strictly older prefix is mature. Stop consumes the remaining tail.
    fn write_input(&mut self, before: Option<SessionTimeUs>, cuts: &mut [InputRange], deadline: Option<Instant>)
        -> Result<(), JournalError>
    {
        if self.input.is_none() { return Ok(()); }
        // Merge cut metadata on the journal thread. Input events stay in FIFO order.
        cuts.sort_unstable_by_key(|cut| cut.start);
        let mut input = self.input.take().expect("minute buffer");
        #[cfg(feature = "dev-log")]
        let (started, queued, mut stripped) = (Instant::now(), input.rows.len(), 0usize);
        let mut cursor = 0;
        while input.rows.front().is_some_and(|(at, ..)| before.is_none_or(|limit| *at < limit)) {
            if deadline.is_some_and(|until| Instant::now() >= until) {
                return Err(self.error(JournalStep::Append, Some(io::ErrorKind::TimedOut.into())));
            }
            let seq = self.summary.rows - input.rows.len() as u64 + 1;
            let (at, bytes, data) = input.rows.pop_front().unwrap();
            let mut row: Value = serde_json::from_slice(&bytes)
                .map_err(|e| self.error(JournalStep::Encode, Some(e.into())))?;
            if self.stream == StreamId::Context {
                // A read can precede its journal receipt. Do not advance the Input cut cursor here.
                let kind = row["kind"].as_str();
                let withdrawn = matches!(kind, Some("focus" | "element")) && cuts.iter().any(|cut| {
                    (!cut.keys_only || kind == Some("focus")) && row["admission_epoch"] == cut.epoch.0
                        && row["started_t_us"].as_i64().unwrap_or(at.0) < cut.end.0
                        && row["completed_t_us"].as_i64().unwrap_or(at.0) >= cut.start.0
                });
                if withdrawn {
                    #[cfg(feature = "dev-log")]
                    { stripped += 1; }
                    row = serde_json::json!({"kind":kind, "recv_t_us":at.0, "admission_epoch":row["admission_epoch"],
                        "approved":false, "source_t_us":null, "source_uncertainty_us":null,
                        "tick_ms":null, "tick_uncertainty_us":null, "late":null});
                    let masked = serde_json::to_vec(&row).map_err(|e| self.error(JournalStep::Encode, Some(e.into())))?;
                    self.write_object(seq, &masked)?;
                } else {
                    self.write_object(seq, &bytes)?;
                }
                input.last = Some(at);
                if data {
                    input.last_data = Some(at);
                    self.counts.count_row(&RowTally::of(&row));
                }
                continue;
            }
            while cuts.get(cursor).is_some_and(|range| range.end <= at) { cursor += 1; }
            if input.remove_payload(&mut row, at, &cuts[cursor..]) {
                writeln!(self.file, "{{\"seq\":{seq}}}").map_err(|e| self.error(JournalStep::Append, Some(e)))?;
                #[cfg(feature = "dev-log")]
                { stripped += 1; self.appended_bytes += 10 + u64::from(seq.ilog10()); }
            } else {
                if row["press_unavailable"] == true {
                    let updated = serde_json::to_vec(&row).map_err(|e| self.error(JournalStep::Encode, Some(e.into())))?;
                    self.write_object(seq, &updated)?;
                } else {
                    self.write_object(seq, &bytes)?;
                }
                input.last = Some(at);
                if data { input.last_data = Some(at); }
            }
        }
        #[cfg(feature = "dev-log")]
        if self.stream == StreamId::Context {
            crate::devlog::devlog!("journal", "context_minute final={} written={} withdrawn={} remaining={} elapsed_us={}",
                before.is_none(), queued - input.rows.len(), stripped, input.rows.len(), started.elapsed().as_micros());
        } else {
            crate::devlog::devlog!("journal", "input_minute final={} written={} id_only={} remaining={} elapsed_us={}",
                before.is_none(), queued - input.rows.len(), stripped, input.rows.len(), started.elapsed().as_micros());
        }
        if before.is_some() {
            self.input = Some(input);
        } else {
            self.summary.last_receipt = input.last;
            self.summary.last_data_receipt = input.last_data;
        }
        Ok(())
    }

    fn append(&mut self, receipt: Option<SessionTimeUs>, object: &[u8]) -> Result<(), JournalError> {
        if self.input.is_some() {
            return self.register_input(receipt.ok_or_else(|| self.error(JournalStep::Order, None))?, object.into(), false);
        }
        if receipt.zip(self.summary.last_receipt).is_some_and(|(received, previous)| received < previous) {
            return Err(self.error(JournalStep::Order, None));
        }
        let seq = self.summary.rows.checked_add(1).ok_or_else(|| self.error(JournalStep::Append, None))?;
        self.write_object(seq, object)?;
        self.summary.rows = seq;
        self.summary.last_receipt = receipt.or(self.summary.last_receipt);
        Ok(())
    }

    fn write_object(&mut self, seq: u64, object: &[u8]) -> Result<(), JournalError> {
        write!(self.file, "{{\"seq\":{seq},").and_then(|()| self.file.write_all(&object[1..]))
            .and_then(|()| self.file.write_all(b"\n"))
            .map_err(|source| self.error(JournalStep::Append, Some(source)))?;
        #[cfg(feature = "dev-log")]
        {
            // Replace the opening brace with {"seq":<decimal>, and add LF.
            self.appended_bytes += object.len() as u64 + 9 + u64::from(seq.ilog10());
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self, kind: Flush) -> Result<(), JournalError> {
        let started = Instant::now();
        self.file.flush().map_err(|source| self.error(JournalStep::BufferedFlush, Some(source)))?;
        self.summary.buffered_flushes += 1;
        if matches!(kind, Flush::Os) {
            self.file.get_ref().sync_all().map_err(|source| self.error(JournalStep::OsFlush, Some(source)))?;
            self.synced_rows = Some(self.summary.rows - self.input.as_ref().map_or(0, |input| input.rows.len() as u64));
            self.summary.os_flushes += 1;
            let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            self.summary.os_flush_max_us = self.summary.os_flush_max_us.max(elapsed);
        }
        Ok(())
    }

    pub(crate) fn error(&self, step: JournalStep, source: Option<io::Error>) -> JournalError {
        JournalError { stream: self.stream, step, source }
    }
}

#[cfg(test)]
mod tests {
    mod ctx10 { include!("ctx10_minute_tests.rs"); }
    use std::{error::Error, fs, num::NonZeroU64};

    use super::*;
    use super::super::{journal_file, outcome::GapRecord};

    type TestResult = Result<(), Box<dyn Error>>;

    #[test]
    fn journal_error_preserves_safe_json_facts() {
        let json = serde_json::from_value::<u64>(serde_json::json!("private row text")).unwrap_err();
        let original = JournalError { stream: StreamId::Input, step: JournalStep::Encode,
            source: Some(io::Error::other(json)) };
        let facts = IoFailure::new(original.source.as_ref().unwrap());
        let source = io::Error::other(facts.clone());
        assert_eq!(IoFailure::new(&source), facts);
        assert!(!source.to_string().contains("private row text"));
    }

    #[test]
    fn ordered_cleanup_keeps_later_scroll_results_in_both_arrival_orders() {
        let mut events = EventRefs::default();
        for input_first in [true, false] {
            let replaced = Arc::new(at(100));
            let live = Arc::new(at(100));
            let event = EventRef { stream: StreamId::Input, seq: StreamSequence(2) };
            events.written(replaced.clone(), event);
            if input_first { events.written(live.clone(), event); }
            events.registered(&live, at(200));
            if !input_first { events.written(live.clone(), event); }
            events.sweep(at(150));
            assert_eq!(events.take(&replaced), None);
            events.sweep(at(200));
            assert_eq!(events.take(&live), Some(event));
            events.written(live, event);
            events.sweep(at(201));
            assert!(events.0.is_empty());
        }
    }

    #[test]
    fn fifo_eviction_retains_only_the_surviving_operation_kinds() {
        let (send, mut receive) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        let reference = Arc::new(at(1));
        let row = QueuedRow { receipt: at(1), object: Box::from(&b"{}"[..]), tally: RowTally::Plain };
        let submit = |entry| send.send(QueuedEntry { entry });
        submit(Entry::Data(row, Vec::new(), Some(vec![reference])));
        submit(Entry::Flush(Flush::Os, at(1), Vec::new(), None));
        for _ in 0..JOURNAL_CAPACITY { submit(Entry::Gaps(at(1), Vec::new())); }
        drop(send);
        for _ in 0..JOURNAL_CAPACITY { assert!(matches!(receive.try_recv().unwrap().entry, Entry::Gaps(..))); }
        assert!(receive.is_closed() && receive.is_empty());
    }

    #[test]
    fn writer_fifo_preserves_only_the_newest_batch() {
        let (send, mut pending) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        for sequence in 1..=2 * JOURNAL_CAPACITY {
            let row = QueuedRow { receipt: at(sequence as i64), object: Box::from(&b"{}"[..]), tally: RowTally::Plain };
            send.send(QueuedEntry { entry: Entry::Data(row, Vec::new(), None) });
            if sequence == JOURNAL_CAPACITY { drop(pending.try_recv().unwrap()); }
        }
        for sequence in JOURNAL_CAPACITY + 1..=2 * JOURNAL_CAPACITY {
            let Entry::Data(row, gaps, _) = pending.try_recv().unwrap().entry else { panic!("expected data") };
            assert!(gaps.is_empty());
            assert_eq!(row.receipt, at(sequence as i64));
        }
        assert!(pending.is_empty());
    }

    #[test]
    fn displaced_flush_and_rewrite_do_not_execute() {
        let (send, mut pending) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        let submit = |entry| send.send(QueuedEntry { entry });
        submit(Entry::Flush(Flush::Os, at(1), Vec::new(), None));
        submit(Entry::CorrectStills(Box::new(|_| panic!("displaced rewrite ran"))));
        for _ in 0..JOURNAL_CAPACITY { submit(Entry::Gaps(at(2), Vec::new())); }
        for _ in 0..JOURNAL_CAPACITY {
            assert!(matches!(pending.try_recv().unwrap().entry, Entry::Gaps(_, _)));
        }
        assert!(pending.is_empty());
    }

    /// A scratch directory, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> io::Result<Self> {
            let root = std::env::temp_dir().join(format!("screen-fix-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root)?;
            Ok(Self(root))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn still_merge_appends_and_flushes_in_the_writer_pass() -> TestResult {
        let scratch = Scratch::new("direct-still")?;
        let path = scratch.0.join("stills.jsonl");
        let mut group = JournalGroup::default();
        let (mut ingress, owner) = group.add(StreamId::Stills, path.clone(),
            |error| panic!("{error}"));
        group.add_still_rows(move |writer, _| {
            assert_eq!(writer.written_rows(), 0);
            ingress.append_still(writer, at(7), serde_json::json!({"kind":"still_dropped"})).unwrap();
            assert_eq!(writer.written_rows(), 1);
            writer.flush(Flush::Os).unwrap();
            false
        });
        let _ = group.service();
        assert_eq!(fs::read_to_string(path)?.lines().count(), 1);
        group.finish();
        let summary = owner.finish()?;
        assert_eq!((summary.offered, summary.data_rows), (1, 1));
        Ok(())
    }

    #[test]
    fn rotation_syncs_queued_journal_rows_and_leaves_evidence_on_its_own_schedule() -> TestResult {
        let scratch = Scratch::new("rotation-journals")?;
        let mut group = JournalGroup::default();
        let rotation = group.connect_rotation();
        let mut streams = Vec::new();
        for stream in [StreamId::Input, StreamId::Context, StreamId::Stills] {
            let path = scratch.0.join(format!("{stream:?}.jsonl"));
            let (mut ingress, owner) = group.add(stream, path.clone(), |e| panic!("{e}"));
            for n in 1..=3 {
                ingress.try_submit(at(n), serde_json::json!({"n": n}))?;
            }
            streams.push((path, ingress, owner));
        }
        let (seen, observations) = mpsc::channel();
        let (evidence, end) = mpsc::channel::<()>();
        let evidence_owner = group.add_source(scratch.0.join("evidence.jsonl"), move |file| {
            seen.send(file.summary().os_flushes).unwrap();
            Ok(end.try_recv().is_err())
        }, |e| panic!("{e}"));
        rotation.send(());
        rotation.send(());
        let _ = group.service();
        for (path, ingress, _) in &streams {
            let expected = if ingress.stream == StreamId::Stills { 3 } else { 0 };
            assert_eq!(fs::read_to_string(path)?.lines().count(), expected);
        }
        assert_eq!(observations.try_recv()?, 0);
        evidence.send(())?;
        let mut owners = Vec::new();
        for (_, ingress, mut owner) in streams {
            drop(ingress);
            drop(owner.final_rows.take());
            owners.push(owner);
        }
        group.finish();
        for owner in owners {
            assert_eq!(owner.finish()?.os_flushes, 2, "rotation and close");
        }
        assert_eq!(evidence_owner.recv()??.os_flushes, 1, "close only");
        Ok(())
    }

    #[test]
    fn rotation_drains_admitted_and_queued_rows_in_order_before_close() -> TestResult {
        let scratch = Scratch::new("rotation-close")?;
        let path = scratch.0.join("input.jsonl");
        let mut group = JournalGroup::default();
        let rotation = group.connect_rotation();
        let (mut input, mut owner) = group.add(StreamId::Input, path.clone(),
            |error| panic!("{error}"));
        for n in 1..=3 {
            input.try_submit(at(n), serde_json::json!({"n": n}))?;
        }
        // One row buffered, two admitted. The last row is still in the ingress FIFO.
        let _ = group.service();
        input.try_submit(at(4), serde_json::json!({"n": 4}))?;
        rotation.send(());
        drop(input);
        let _ = group.service();
        assert!(fs::read(&path)?.is_empty());
        drop(owner.final_rows.take());
        group.finish();
        let rows = fs::read_to_string(path)?;
        let order = rows.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["n"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(order, [1, 2, 3, 4]);
        let summary = owner.finish()?;
        assert_eq!(summary.data_rows, 4);
        assert_eq!(summary.os_flushes, 2);
        Ok(())
    }

    #[test]
    fn rotation_flush_reports_failed_stream_and_services_other_streams() -> TestResult {
        let scratch = Scratch::new("rotation-write-error")?;
        let path = scratch.0.join("input.jsonl");
        let mut group = JournalGroup::default();
        let rotation = group.connect_rotation();
        let (reported, errors) = mpsc::channel();
        let (mut input, owner) = group.add_with_health(StreamId::Input, path,
            move |error| { reported.send((error.stream, error.step)).unwrap(); },
            |journal| {
                // Buffering a small row succeeds; draining it to this handle fails.
                journal.file = BufWriter::new(File::open(&journal.path).unwrap());
            }, None);
        let stills_path = scratch.0.join("stills.jsonl");
        let (mut stills, _stills_owner) = group.add(StreamId::Stills, stills_path.clone(),
            |e| panic!("{e}"));
        let _ = group.service();
        input.try_submit(at(1), serde_json::json!({"n": 1}))?;
        input.input_minute(at(2), vec![])?;
        stills.try_submit(at(1), serde_json::json!({"n": 1}))?;
        rotation.send(());
        let _ = group.service();
        assert_eq!(errors.try_recv()?, (StreamId::Input, JournalStep::BufferedFlush));
        let error = owner.finish().unwrap_err();
        assert_eq!((error.stream, error.step), (StreamId::Input, JournalStep::BufferedFlush));
        assert!(error.source.is_some());
        assert_eq!(fs::read_to_string(stills_path)?.lines().count(), 1);
        Ok(())
    }

    #[test]
    fn capture_health_accepts_ordinary_and_video_reports_after_drains() {
        let (health, receive) = capture_health_channel();
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        let video = crate::package::finalize::video_failure_health(failure, MonitorId(1), at(10));
        let ordinary = HealthRecord { kind: HealthKind::EncoderCandidateRejected, ..video };
        let second = health.clone();
        for index in 0..MAX_CAPTURE_HEALTH {
            let sender = if index % 2 == 0 { &health } else { &second };
            sender.try_send((ordinary, None)).unwrap();
            assert!(receive.try_iter().next().is_some());
        }
        second.try_send((ordinary, None)).unwrap();
        health.try_send((video, None)).unwrap();
        second.try_send((HealthRecord { monitor: Some(MonitorId(2)), ..video }, Some(at(9)))).unwrap();
        assert_eq!(receive.try_iter().count(), 3);
        #[cfg(feature = "dev-log")]
        {
            let stats = &receive.1;
            let [ordinary, video] = &stats.traffic;
            assert_eq!(ordinary.received.load(Ordering::Relaxed), MAX_CAPTURE_HEALTH as u64 + 1);
            assert_eq!(video.received.load(Ordering::Relaxed), 2);
            assert_eq!(ordinary.depth(), Some(0));
            assert_eq!(video.depth(), Some(0));
        }
    }

    #[test]
    fn health_close_keeps_survivors_and_refuses_subsequent_reports() {
        let (send, receive) = capture_health_channel();
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        let video = crate::package::finalize::video_failure_health(failure, MonitorId(1), at(10));
        let ordinary = HealthRecord { kind: HealthKind::EncoderCandidateRejected, ..video };
        for _ in 0..MAX_CAPTURE_HEALTH { send.try_send((ordinary, None)).unwrap(); }
        send.try_send((video, None)).unwrap();
        receive.0.close();
        assert!(matches!(send.try_send((ordinary, Some(at(11)))),
            Err(mpsc::TrySendError::Disconnected((record, pause)))
                if record.kind == ordinary.kind && pause == Some(at(11))));
        let retained: Vec<_> = receive.try_iter().map(|(record, _)| record.kind).collect();
        assert_eq!(retained.len(), MAX_CAPTURE_HEALTH);
        assert!(retained[..MAX_CAPTURE_HEALTH - 1].iter().all(|kind| *kind == ordinary.kind));
        assert_eq!(retained.last(), Some(&video.kind));
        #[cfg(feature = "dev-log")]
        {
            let [ordinary, video] = &receive.1.traffic;
            assert_eq!(ordinary.replaced.load(Ordering::Relaxed), 1);
            assert_eq!(ordinary.closed.load(Ordering::Relaxed), 1);
            assert_eq!(video.replaced.load(Ordering::Relaxed), 0);
            assert_eq!(video.accepted.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn health_closes_before_launch_and_before_context_failure_callback() -> TestResult {
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        let report = crate::package::finalize::video_failure_health(failure, MonitorId(2), at(12));
        let (early, receive) = capture_health_channel();
        drop(receive);
        assert!(matches!(early.try_send((report, None)), Err(mpsc::TrySendError::Disconnected(_))));

        let scratch = Scratch::new("context-health-create-failure")?;
        let (send, receive) = capture_health_channel();
        let mut group = JournalGroup::default();
        let during_failure = send.clone();
        let (_ingress, owner) = group.add_context(scratch.0.clone(),
            receive, move |_| {
                assert!(matches!(during_failure.try_send((report, None)), Err(mpsc::TrySendError::Disconnected(_))));
            });
        let _ = group.service();
        assert!(owner.finish().is_err());
        assert!(matches!(send.try_send((report, None)), Err(mpsc::TrySendError::Disconnected(_))));
        Ok(())
    }

    #[test]
    fn idle_context_services_due_health_at_both_periodic_deadlines() -> TestResult {
        let scratch = Scratch::new("context-health-periodic")?;
        let path = scratch.0.join("context.jsonl");
        let mut writer = JournalFile::create(StreamId::Context, path.clone())?;
        let (send, receive) = capture_health_channel();
        let mut health = CaptureHealth { incoming: Some(receive), ..Default::default() };
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        let report = |monitor, time| crate::package::finalize::video_failure_health(failure, MonitorId(monitor), at(time));
        send.try_send((report(1, 11), None)).unwrap();
        send.try_send((report(2, 9), None)).unwrap();
        writer.begin_context_minute();
        writer.data(at(10), br#"{"recv_t_us":10}"#, &RowTally::Plain)?;
        let mut disk = Instant::now();
        let mut buffered = disk - BUFFER_INTERVAL;
        writer.service_deadlines(&mut buffered, &mut disk, Some(&mut health))?;
        assert_eq!(writer.written_rows(), 2);
        assert!(fs::read(&path)?.is_empty());
        assert_eq!(writer.synced_rows(), None);
        send.try_send((report(3, 10), None)).unwrap();
        disk = Instant::now() - DISK_INTERVAL;
        writer.service_deadlines(&mut buffered, &mut disk, Some(&mut health))?;
        assert_eq!(writer.written_rows(), 3);
        assert_eq!(writer.synced_rows(), Some(0));
        assert_eq!(health.ordinary.len(), 1);
        assert_eq!(health.ordinary.front().unwrap().detected, at(11));
        writer.write_input(None, &mut [], None)?;
        health.finish(&mut writer)?;
        assert!(matches!(send.try_send((report(4, 12), None)), Err(mpsc::TrySendError::Disconnected(_))));
        assert_eq!(writer.finish()?.health_rows, 3);
        Ok(())
    }

    #[test]
    fn r17_context_pause_finishes_after_flush_once() -> TestResult {
        let scratch = Scratch::new("context-pause-flush")?;
        let path = scratch.0.join("context.jsonl");
        let mut group = JournalGroup::default();
        let (observed, flushes) = mpsc::channel();
        let (mut ingress, mut owner) = group.add_with_health(StreamId::Context, path.clone(),
            |e| panic!("{e}"), move |journal| { observed.send(journal.summary.os_flushes).unwrap(); }, None);
        let (done, events) = mpsc::channel();
        ingress.submit_boundary(at(10), [serde_json::json!({"kind":"pause","cutoff_t_us":10,"reasons":["user"]})])?;
        ingress.pause();
        ingress.request_pause_flush(at(10), move || { done.send(()).unwrap(); })?;
        ingress.request_flush(Flush::Os, at(11))?;
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let _ = group.service(); // Pause row only.
        let prior = flushes.try_recv()?;
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let _ = group.service();
        events.try_recv()?;
        assert!(fs::read(&path)?.is_empty());
        assert!(flushes.try_recv()? > prior);
        drop(ingress);
        drop(owner.final_rows.take());
        group.finish();
        assert!(owner.finish()?.os_flushes >= 2);
        let row: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
        assert_eq!(row["cutoff_t_us"], 10);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        Ok(())
    }

    #[test]
    fn r17_context_pause_failed_flush_does_not_finish() -> TestResult {
        let scratch = Scratch::new("context-pause-error")?;
        let mut group = JournalGroup::default();
        let (mut ingress, owner) = group.add_with_health(StreamId::Context, scratch.0.join("context.jsonl"),
            |_| {}, |journal| {
                if journal.summary.rows == 0 {
                    journal.file = BufWriter::new(File::open(&journal.path).unwrap());
                    // Force a real buffered write on the read-only fixture handle.
                    journal.file.write_all(b"x").unwrap();
                }
            }, None);
        let _ = group.service();
        ingress.submit_boundary(at(10), [serde_json::json!({"kind":"pause","cutoff_t_us":10,"reasons":["user"]})])?;
        ingress.pause();
        ingress.request_pause_flush(at(10), || panic!("failed flush completed Pause"))?;
        drop(ingress);
        let _ = group.service();
        let _ = group.service();
        assert!(group.streams.is_empty());
        assert_eq!(owner.finish().unwrap_err().step, JournalStep::BufferedFlush);
        Ok(())
    }

    #[test]
    fn context_flush_includes_detected_health_through_its_boundary_once() -> TestResult {
        let scratch = Scratch::new("context-health-boundary")?;
        let path = scratch.0.join("context.jsonl");
        let mut group = JournalGroup::default();
        let rotation = group.connect_rotation();
        let (health, receive) = capture_health_channel();
        let (mut ingress, mut owner) = group.add_context(path.clone(),
            receive, |e| panic!("{e}"));
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        for (monitor, time) in [(2, 11), (1, 10)] {
            let record = crate::package::finalize::video_failure_health(failure, MonitorId(monitor), at(time));
            health.try_send((record, None)).unwrap();
        }
        ingress.request_flush(Flush::Os, at(10))?;
        let _ = group.service();
        assert!(fs::read(&path)?.is_empty());
        ingress.input_minute(at(11), vec![])?;
        let _ = group.service();
        let row: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        assert_eq!(row["detected_t_us"], 10);
        // An older detection arrives after the explicit flush. No new Context packet follows.
        let late = crate::package::finalize::video_failure_health(failure, MonitorId(3), at(9));
        health.try_send((late, None)).unwrap();
        rotation.send(());
        let _ = group.service();
        assert_eq!(fs::read_to_string(&path)?.lines().count(), 1);
        ingress.input_minute(at(11), vec![])?;
        let _ = group.service();
        let rotated = fs::read_to_string(&path)?;
        let rows = rotated.lines().map(serde_json::from_str::<Value>).collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["detected_t_us"], 9);
        assert_eq!(rows[1]["recv_t_us"], 10);
        drop(ingress);
        drop(health);
        drop(owner.final_rows.take());
        group.finish();
        assert_eq!(owner.finish()?.health_rows, 3);
        let rows = fs::read_to_string(path)?;
        let times = rows.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["detected_t_us"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(times, [10, 9, 11]);
        Ok(())
    }

    #[test]
    fn paused_health_and_late_png_failure_are_accounted_once() -> TestResult {
        let scratch = Scratch::new("context-health-pauses")?;
        let path = scratch.0.join("context.jsonl");
        let mut group = JournalGroup::default();
        let (health, receive) = capture_health_channel();
        let (mut ingress, mut owner) = group.add_context(path.clone(),
            receive, |e| panic!("{e}"));
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Stills, "fixture", None);
        let report = |time| HealthRecord {
            kind: HealthKind::StillWriteFailure, failure, detected: at(time), first_affected: Some(at(time)),
            ongoing: false, monitor: None, count: None,
        };
        health.try_send((report(12), Some(at(10)))).unwrap();
        ingress.submit_boundary(at(20), [serde_json::json!({
            "kind": "resume", "paused_start_t_us": 10, "suppressed_health": {}
        })])?;
        let _ = group.service();
        health.try_send((report(32), Some(at(30)))).unwrap();
        drop(ingress);
        let _ = group.service();
        health.try_send((report(41), None)).unwrap();
        drop(health);
        drop(owner.final_rows.take());
        group.finish();
        let summary = owner.finish()?;
        assert_eq!(summary.paused_health.get(&HealthKind::StillWriteFailure), Some(&2));
        let rows = fs::read_to_string(path)?.lines().map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["suppressed_health"]["still_write_failure"], 1);
        assert_eq!(rows.iter().filter(|row| row["detected_t_us"] == 41).count(), 1);
        assert_eq!(rows.iter().filter(|row| row["counts"]["still_write_failure"] == 1).count(), 1);
        Ok(())
    }

    #[test]
    fn closing_context_syncs_again_only_for_new_rows() -> TestResult {
        let scratch = Scratch::new("context-final-sync")?;
        for (early, late) in [(false, false), (false, true), (true, false), (true, true)] {
            let path = scratch.0.join(format!("context-{early}-{late}.jsonl"));
            let mut group = JournalGroup::default();
            let (health, receive) = capture_health_channel();
            let (ingress, mut owner) = group.add_context(path.clone(),
                receive, |e| panic!("{e}"));
            if early {
                let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
                let record = crate::package::finalize::video_failure_health(failure, MonitorId(2), at(9));
                health.try_send((record, None)).unwrap();
                ingress.seal(at(9))?;
            } else {
                drop(ingress);
            }
            let _ = group.service();
            let prefix = fs::read_to_string(&path)?;
            assert_eq!(prefix.lines().count(), usize::from(early));
            if early {
                assert_eq!(serde_json::from_str::<Value>(&prefix)?["detected_t_us"], 9);
            }
            if late {
                let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
                let record = crate::package::finalize::video_failure_health(failure, MonitorId(1), at(10));
                health.try_send((record, None)).unwrap();
            }
            drop(health);
            drop(owner.final_rows.take());
            group.finish();
            let summary = owner.finish()?;
            assert_eq!(summary.os_flushes, 1 + u64::from(late));
            let rows = fs::read_to_string(path)?;
            assert_eq!(rows.lines().count(), usize::from(early) + usize::from(late));
            if late {
                let row: Value = serde_json::from_str(rows.lines().last().unwrap())?;
                assert_eq!(row["detected_t_us"], 10);
                assert_eq!(row["recv_t_us"], 10);
            }
        }
        Ok(())
    }

    #[test]
    fn readable_prefix_excludes_later_tail_and_requires_complete_boundary() -> TestResult {
        let scratch = Scratch::new("readable-prefix")?;
        let path = scratch.0.join("frames.jsonl");
        let mut writer = JournalFile::create(StreamId::Frames, path.clone())?;
        writer.data(at(1), br#"{"recv_t_us":1,"frame":1}"#, &RowTally::Plain)?;
        let prefix = writer.readable_prefix()?;
        assert_eq!(prefix.rows, 1);
        assert_eq!(writer.summary.os_flushes, 0, "read visibility must not force disk sync");
        writer.data(at(2), br#"{"recv_t_us":2,"frame":2}"#, &RowTally::Plain)?;
        writer.flush(Flush::Buffered)?;
        let mut reader = super::super::revocation::rows::Rows::prefix(&path, prefix.rows, prefix.bytes)?;
        assert_eq!(reader.next(&|| Ok(()))?.unwrap()["frame"], 1);
        assert!(reader.next(&|| Ok(()))?.is_none());
        let mut truncated = super::super::revocation::rows::Rows::prefix(&path, 1, prefix.bytes - 1)?;
        assert!(truncated.next(&|| Ok(())).is_err());
        let mut wrong_count = super::super::revocation::rows::Rows::prefix(&path, 0, prefix.bytes)?;
        assert!(wrong_count.next(&|| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn r17_pairing_late_withdrawal() -> TestResult {
        use serde_json::json;
        let scratch = Scratch::new("r17-pairing-revoke")?;
        for (family, field, code) in [("key", "vk", 0xa0), ("pointer", "button", 1)] {
            for device in [None, Some(4), Some(5)] {
                let path = scratch.0.join(format!("{family}-{device:?}.jsonl"));
                let (mut input, owner) = JournalOwner::spawn(StreamId::Input, path.clone(),
                    |error| panic!("{error}"))?;
                let mut down = json!({"kind":format!("{family}_down"), "admission_epoch":1});
                down[field] = json!(code);
                if let Some(id) = device {
                    down["device"] = json!({"status":"observed","detail":id});
                } else {
                    down["device"] = json!({"status":"unavailable","detail":"not_observed"});
                    down["synthetic"] = json!(true);
                    down["boundary"] = json!("synchronization");
                }
                let mut up = json!({"kind":format!("{family}_up"),"admission_epoch":1,
                    "device":{"status":"observed","detail":4}});
                up[field] = json!(code);
                input.try_submit(at(10), down)?;
                input.try_submit(at(20), up)?;
                input.revoke_input(vec![InputRange { keys_only: false, epoch: crate::protocol::AdmissionEpoch(1),
                    start: at(10), end: at(20) }], None);
                input.seal(at(20))?;
                let summary = owner.finish()?;
                assert_eq!(summary.rows, 2);
                let body = fs::read_to_string(path)?;
                let rows: Vec<Value> = body.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
                assert_eq!(rows[0], serde_json::json!({"seq":1}));
                assert_eq!(rows[1]["seq"], 2);
                let marked = rows[1]["press_unavailable"] == true;
                let pairs = [(at(10), rows[0].clone()), (at(20), rows[1].clone())];
                let strict = crate::package::check_input_pairs(&pairs);
                assert_eq!((marked, strict), (device != Some(5), device != Some(5)));
                eprintln!("PERF_LAST phase=pairing_revoke family={family} down_device={device:?} marked={marked} strict={strict}");
            }
        }
        Ok(())
    }

    #[test]
    fn r17_pairing_withdrawal_preserves_ambiguous_up() -> TestResult {
        use serde_json::json;
        let scratch = Scratch::new("r17-ambiguous-up")?;
        let path = scratch.0.join("input.jsonl");
        let (mut input, owner) = JournalOwner::spawn(StreamId::Input, path.clone(), |error| panic!("{error}"))?;
        for (t, kind, device) in [(1,"key_down",4), (2,"key_down",5),
            (3,"key_up",0), (4,"key_up",4), (5,"key_up",5)] {
            let mut row = json!({"kind":kind,"vk":65,"scan":30,"admission_epoch":1});
            if device != 0 { row["device"] = json!({"status":"observed","detail":device}); }
            input.try_submit(at(t), row)?;
        }
        input.revoke_input(vec![InputRange { keys_only: false, epoch: crate::protocol::AdmissionEpoch(1),
            start: at(1), end: at(2) }], None);
        input.seal(at(5))?;
        owner.finish()?;
        let body = fs::read_to_string(path)?;
        let rows: Vec<Value> = body.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], serde_json::json!({"seq":1}));
        assert_ne!(rows[2]["press_unavailable"], true);
        assert_eq!(rows[3]["press_unavailable"], true);
        assert_ne!(rows[4]["press_unavailable"], true);
        Ok(())
    }

    #[test]
    fn input_revocation_keeps_numbers_and_removes_payloads() -> TestResult {
        let scratch = Scratch::new("input-revocation")?;
        let path = scratch.0.join("input.jsonl");
        let (mut input, owner) = JournalOwner::spawn(StreamId::Input, path.clone(),
            |error| panic!("{error}"))?;
        for (t, value) in [
            (9, serde_json::json!({"kind":"pointer_move","admission_epoch":1})),
            (10, serde_json::json!({"kind":"key_down","admission_epoch":1,"vk":65,"text":"private"})),
            (11, serde_json::json!({"kind":"text_commit","admission_epoch":1,"text":"private"})),
            (12, serde_json::json!({"kind":"input_health","admission_epoch":1})),
            (13, serde_json::json!({"kind":"pointer_move","admission_epoch":2})),
            (14, serde_json::json!({"kind":"key_up","admission_epoch":1,"vk":65})),
        ] {
            input.try_submit(at(t), value)?;
        }
        input.revoke_input(vec![
            InputRange { keys_only: false, epoch: crate::protocol::AdmissionEpoch(0), start: at(9), end: at(11) },
            InputRange { keys_only: false, epoch: crate::protocol::AdmissionEpoch(1), start: at(10), end: at(14) },
        ], None);
        input.seal(at(14))?;
        let summary = owner.finish()?;
        assert_eq!((summary.rows, summary.data_rows, summary.offered), (6, 6, 6));
        let body = fs::read_to_string(path)?;
        assert!(!body.contains("private"));
        let rows: Vec<Value> = body.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
        assert_eq!(rows[0]["kind"], "pointer_move");
        assert_eq!(rows[1], serde_json::json!({"seq":2}));
        assert_eq!(rows[2], serde_json::json!({"seq":3}));
        assert_eq!(rows[3]["kind"], "input_health");
        assert_eq!(rows[4]["kind"], "pointer_move");
        assert_eq!(rows[5]["press_unavailable"], true);
        assert_eq!(rows[5]["seq"], 6);
        Ok(())
    }

    #[test]
    fn r17_id_only_link_before_disk_pause_resume_and_stop() -> TestResult {
        use serde_json::json;
        let scratch = Scratch::new("input-link")?;
        let path = scratch.0.join("input.jsonl");
        let mut group = JournalGroup::default();
        let (mut input, mut owner) = group.add(StreamId::Input, path.clone(), |e| panic!("{e}"));
        let key = Arc::new(at(1));
        input.submit(at(1), json!({"kind":"pointer_move","admission_epoch":1}), Some(vec![key.clone()]))?;
        let _ = group.service();
        assert_eq!(group.events.take(&key).unwrap().seq.0, 1);
        input.request_flush(Flush::Os, at(2))?;
        input.pause();
        let _ = group.service();
        assert!(fs::read(&path)?.is_empty());
        input.resume();
        input.try_submit(at(3), json!({"kind":"pointer_move","admission_epoch":2}))?;
        let cuts = vec![InputRange { keys_only:false, epoch:crate::protocol::AdmissionEpoch(1),
            start:at(1), end:at(4) }];
        input.input_minute(at(3), cuts.clone())?;
        for _ in 0..2 { let _ = group.service(); }
        assert_eq!(fs::read_to_string(&path)?, "{\"seq\":1}\n");
        input.revoke_input(cuts,None);
        input.seal(at(4))?;
        drop(owner.final_rows.take());
        group.finish();
        let summary = owner.finish()?;
        assert_eq!((summary.rows, summary.last_receipt), (2,Some(at(3))));
        let body = fs::read_to_string(&path)?;
        let last: Value = serde_json::from_str(body.lines().last().unwrap())?;
        assert_eq!((last["seq"].as_u64(),last["admission_epoch"].as_u64()),(Some(2),Some(2)));
        Ok(())
    }

    #[test]
    fn r17_id_only_all_private_no_summary_time() -> TestResult {
        let scratch = Scratch::new("all-private")?;
        let path = scratch.0.join("input.jsonl");
        let (mut input, owner) = JournalOwner::spawn(StreamId::Input, path.clone(), |e| panic!("{e}"))?;
        input.try_submit(at(7),serde_json::json!({"kind":"redacted","field_start_t_us":1,
            "field_end_t_us":7,"key_count":5,"admission_epoch":1}))?;
        input.seal(at(8))?;
        let summary = owner.finish()?;
        assert_eq!((summary.rows,summary.last_receipt,summary.last_data_receipt),(1,None,None));
        assert_eq!(fs::read_to_string(path)?, "{\"seq\":1}\n");
        Ok(())
    }

    #[test]
    fn r17_id_only_minute_and_stop() -> TestResult {
        use serde_json::json;
        let scratch = Scratch::new("minute-input")?;
        let path = scratch.0.join("input.jsonl");
        let mut file = JournalFile::create(StreamId::Input, path.clone())?;
        for (t, kind) in [(1,"pointer_move"),(2,"redacted"),(3,"key_down"),(4,"key_up"),(5,"redacted")] {
            let bytes = serde_json::to_vec(&json!({"recv_t_us":t,"kind":kind,"vk":65,"admission_epoch":1}))?;
            file.data(at(t), &bytes, &RowTally::Plain)?;
        }
        file.flush(Flush::Os)?;
        assert!(fs::read(&path)?.is_empty());
        assert_eq!(file.written_rows(), 5);
        let mut cuts = [InputRange { keys_only:true, epoch:crate::protocol::AdmissionEpoch(1), start:at(1), end:at(4) }];
        file.write_input(Some(at(4)), &mut cuts, None)?;
        file.flush(Flush::Os)?;
        let text = fs::read_to_string(&path)?;
        assert_eq!(text.lines().count(), 3);
        assert!(text.ends_with("{\"seq\":2}\n{\"seq\":3}\n"));
        file.write_input(None, &mut [], None)?;
        let summary = file.finish()?;
        assert_eq!((summary.last_receipt, summary.last_data_receipt), (Some(at(4)),Some(at(4))));
        let text = fs::read_to_string(path)?;
        let rows: Vec<Value> = text.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
        assert_eq!(rows[3]["press_unavailable"], true);
        assert_eq!(rows[4], json!({"seq":5}));
        Ok(())
    }

    #[test]
    fn r17_id_only_stop_deadline_never_writes_private_payload() -> TestResult {
        let scratch = Scratch::new("input-stop")?;
        let path = scratch.0.join("input.jsonl");
        let (mut input, owner) = JournalOwner::spawn(StreamId::Input, path.clone(), |_| {})?;
        input.try_submit(at(1), serde_json::json!({"kind":"redacted","field_start_t_us":1}))?;
        input.revoke_input(vec![], Some(Instant::now()));
        input.seal(at(2))?;
        assert!(owner.finish().is_err());
        assert!(fs::read(path)?.is_empty());
        Ok(())
    }

    #[test]
    fn input_rewrite_only_cleans_up_its_own_staging_file() -> TestResult {
        for collision in [false, true] {
            let scratch = Scratch::new("input-create-race")?;
            let path = scratch.0.join("input.jsonl");
            let pending = path.with_extension("revocation.pending");
            let mut writer = JournalFile::create(StreamId::Input, path.clone())?;
            writer.data(at(1), br#"{"recv_t_us":1,"kind":"pointer_move"}"#, &RowTally::Plain)?;
            writer.write_input(None, &mut [], None)?;
            writer.readable_prefix()?;
            let original = fs::read(&path)?;
            let first = std::cell::Cell::new(true);
            let result = writer.rewrite(&pending, |_| Err(io::Error::other("transform failed")), &|| {
                if collision && first.replace(false) { fs::write(&pending, b"other owner")?; }
                Ok(())
            });
            let error = result.err().expect("rewrite must fail");
            assert_eq!(error.step, JournalStep::Rewrite);
            assert_eq!(fs::read(path)?, original);
            if collision {
                assert_eq!(error.source.unwrap().kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(fs::read(pending)?, b"other owner");
            } else {
                assert!(error.source.unwrap().to_string().contains("transform failed"));
                assert!(!pending.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn rewrite_uses_current_tail_preserves_identity_and_resumes_append() -> TestResult {
        let scratch = Scratch::new("current-rewrite")?;
        let path = scratch.0.join("stills.jsonl");
        let mut writer = JournalFile::create(StreamId::Stills, path.clone())?;
        writer.data(at(1), br#"{"kind":"still","recv_t_us":1,"file":"one.png"}"#, &RowTally::Plain)?;
        let lookup = writer.readable_prefix()?;
        // Tail accepted while correction was being prepared must survive.
        writer.data(at(2), br#"{"kind":"still","recv_t_us":2,"file":"two.png"}"#, &RowTally::Plain)?;
        writer.summary.offered = 2;
        let mut writer = writer.rewrite(&scratch.0.join("stills.pending"), |row| {
            if row["seq"] == 1 {
                row["kind"] = serde_json::json!("still_dropped");
                row["reason"] = serde_json::json!("revoked");
                row.as_object_mut().unwrap().remove("file");
            }
            Ok(())
        }, &|| Ok(()))?;
        assert_eq!(lookup.rows, 1);
        assert_eq!(writer.summary().rows, 2);
        assert_eq!(writer.summary().offered, 2);
        assert_eq!(writer.summary().data_rows, 2);
        assert_eq!(writer.summary().unavailable_by_reason.get("revoked"), Some(&1));
        writer.data(at(3), br#"{"kind":"still","recv_t_us":3,"file":"three.png"}"#, &RowTally::Plain)?;
        let prefix = writer.readable_prefix()?;
        assert_eq!(prefix.rows, 3);
        use super::super::revocation::rows::Rows;
        let boundary = Rows::after_sequence(&path, 1, prefix, &|| Ok(()))?;
        assert_ne!(boundary, lookup.bytes);
        let mut tail = Rows::resume_prefix(&path, 1, boundary, prefix)?;
        assert_eq!(tail.next(&|| Ok(()))?.unwrap()["file"], "two.png");
        let mut rows = super::super::revocation::rows::Rows::prefix(&path, prefix.rows, prefix.bytes)?;
        let first = rows.next(&|| Ok(()))?.unwrap();
        assert_eq!(first["seq"], 1); assert_eq!(first["recv_t_us"], 1);
        assert_eq!(first["kind"], "still_dropped");
        assert_eq!(rows.next(&|| Ok(()))?.unwrap()["file"], "two.png");
        let last = rows.next(&|| Ok(()))?.unwrap();
        assert_eq!(last["seq"], 3); assert_eq!(last["recv_t_us"], 3);
        assert!(rows.next(&|| Ok(()))?.is_none());
        Ok(())
    }

    #[test]
    fn rewrite_rejects_identity_change_and_preserves_original_on_transform_failure() -> TestResult {
        for change_identity in [false, true] {
            let scratch = Scratch::new(if change_identity { "rewrite-sequence" } else { "rewrite-error" })?;
            let path = scratch.0.join("frames.jsonl");
            let mut writer = JournalFile::create(StreamId::Frames, path.clone())?;
            writer.data(at(1), br#"{"recv_t_us":1,"frame":1}"#, &RowTally::Plain)?;
            writer.readable_prefix()?;
            let original = fs::read(&path)?;
            let result = writer.rewrite(&scratch.0.join("frames.pending"), |row| {
                if change_identity { row["seq"] = serde_json::json!(9); Ok(()) }
                else { Err(io::Error::other("injected transform failure")) }
            }, &|| Ok(()));
            let error = result.err().expect("invalid correction must fail");
            assert_eq!(error.step, JournalStep::Rewrite);
            assert_eq!(fs::read(&path)?, original);
            if !change_identity { assert!(error.source.unwrap().to_string().contains("injected transform failure")); }
        }
        Ok(())
    }

    fn at(us: i64) -> SessionTimeUs {
        SessionTimeUs(us)
    }

    fn ordinary(count: u64, first: i64, last: i64) -> LossEvidence {
        let count = NonZeroU64::new(count).expect("a nonzero count");
        LossEvidence::ordinary(LossReason::QueueOverflow, Some(LossProducer::KeyboardHook), count, at(first), at(last))
    }

    #[test]
    fn displaced_rows_do_not_replay_their_attached_gaps() -> TestResult {
        let scratch = Scratch::new("journal-transport-loss")?;
        let path = scratch.0.join("input.jsonl");
        let (mut ingress, owner) = JournalOwner::spawn(StreamId::Input, path.clone(),
            |_| {})?;
        let (entered, waiting) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        ingress.queue(Entry::CorrectStills(Box::new(move |writer| {
            entered.send(()).unwrap();
            resume.recv().unwrap();
            Ok(writer)
        })))?;
        waiting.recv()?;
        ingress.record_loss(ordinary(3, 0, 0), at(0))?;
        for i in 1..=JOURNAL_CAPACITY * 3 {
            ingress.try_submit(at(i as i64), serde_json::json!({"sample":i}))?;
        }
        drop(ingress);
        release.send(())?;
        let summary = owner.finish()?;
        assert_eq!(summary.data_rows, JOURNAL_CAPACITY as u64);
        assert_eq!(summary.dropped, 0);
        let mut samples = Vec::new();
        let journal = fs::read_to_string(path)?;
        for line in journal.lines() {
            let row: Value = serde_json::from_str(line)?;
            if let Some(sample) = row["sample"].as_u64() { samples.push(sample); }
        }
        let last = (3 * JOURNAL_CAPACITY) as u64;
        assert!(serde_json::to_value(&summary)?.get("evicted_data").is_none());
        assert_eq!(samples, ((2 * JOURNAL_CAPACITY) as u64 + 1..=last).collect::<Vec<_>>());
        assert_eq!(journal.lines().count(), JOURNAL_CAPACITY);
        Ok(())
    }

    #[test]
    fn stop_keeps_written_prefix_and_surviving_fifo_tail() -> TestResult {
        let scratch = Scratch::new("two-stage-prefix")?;
        let path = scratch.0.join("input.jsonl");
        let mut group = JournalGroup::default();
        let (mut ingress, mut owner) = group.add(StreamId::Input, path.clone(),
            |error| panic!("{error}"));
        let limit = JOURNAL_CAPACITY as i64;
        for seq in 1..=2 * limit + 1 {
            ingress.try_submit(at(seq), serde_json::json!({"sample": seq}))?;
            // Service a single row before the producer continues.
            if seq == limit { let _ = group.service(); }
        }
        ingress.seal(at(2 * limit + 1))?;
        drop(owner.final_rows.take());
        group.finish();
        let summary = owner.finish()?;
        assert_eq!(summary.data_rows, (limit + 1) as u64);
        assert_eq!(summary.dropped, 0);
        let rows = fs::read_to_string(path)?;
        let samples = rows.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|row| row["sample"].as_i64());
        assert!(samples.eq(std::iter::once(1).chain(limit + 2..=2 * limit + 1)));
        Ok(())
    }

    #[test]
    fn missing_last_row_is_not_recreated_by_stop() -> TestResult {
        let scratch = Scratch::new("queued-prefix")?;
        for boundary in [false, true] {
            let mut group = JournalGroup::default();
            let (mut ingress, mut owner) = group.add(StreamId::Context, scratch.0.join(format!("{boundary}.jsonl")),
                |error| panic!("{error}"));
            let row = serde_json::json!({"sample": 1});
            if boundary {
                ingress.submit_boundary(at(7), [row])?;
            } else {
                ingress.try_submit(at(7), row)?;
            }
            // Displace the last row without adding a newer data receipt.
            for _ in 0..JOURNAL_CAPACITY {
                ingress.queue(Entry::Gaps(at(7), Vec::new()))?;
            }
            ingress.seal(at(7))?;
            drop(owner.final_rows.take());
            group.finish();
            let summary = owner.finish()?;
            assert_eq!(summary.data_rows, 0);
            assert_eq!(summary.dropped, 0);
        }
        Ok(())
    }

    #[test]
    fn sensitive_loss_never_gap_row() -> TestResult {
        let scratch = Scratch::new("journal-sensitive-loss")?;
        let path = scratch.0.join(journal_file(StreamId::Input));
        fs::create_dir_all(path.parent().expect("a journal directory"))?;
        let (mut ingress, owner) = JournalOwner::spawn(StreamId::Input, path.clone(), |_| {})?;
        let key_count = NonZeroU64::new(2).expect("a nonzero count");
        ingress.record_loss(LossEvidence::sensitive(LossReason::QueueOverflow, Some(LossProducer::KeyboardHook), key_count), at(10))?;
        ingress.record_loss(ordinary(3, 5, 10), at(10))?;
        // The same reason and producer merge into one pending gap.
        ingress.record_loss(ordinary(1, 12, 15), at(20))?;
        // A lower admission and a reversed range are order errors.
        assert_eq!(ingress.record_loss(ordinary(1, 1, 1), at(19)).map_err(|error| error.step).err(), Some(JournalStep::Order));
        assert_eq!(ingress.record_loss(ordinary(1, 30, 25), at(40)).map_err(|error| error.step).err(), Some(JournalStep::Order));
        drop(ingress);
        let summary = owner.finish()?;

        let journal = fs::read_to_string(path)?;
        let rows: Vec<&str> = journal.lines().collect();
        assert_eq!(rows.len(), 1);
        let row: Value = serde_json::from_str(rows[0])?;
        assert_eq!((row["kind"].as_str(), row["recv_t_us"].as_i64()), (Some("gap"), Some(20)));
        assert_eq!(serde_json::from_value::<GapRecord>(row)?, GapRecord {
            reason: LossReason::QueueOverflow, producer: Some(LossProducer::KeyboardHook), count: Some(4), count_known: true,
            first_recv_t_us: at(5), last_recv_t_us: at(15),
            first_source_seq: None, last_source_seq: None, first_qpc: None, last_qpc: None,
        });
        assert_eq!((summary.gap_rows, summary.dropped), (1, 4));
        assert_eq!(summary.dropped_by_reason.get(&LossReason::QueueOverflow), Some(&DroppedTotal {
            gap_items: 4, unknown_gaps: 0, sensitive_items: 2, sensitive_unknown: 0,
        }));
        Ok(())
    }
}
