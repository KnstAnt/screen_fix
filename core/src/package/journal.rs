//! A bounded ingress and one append-only file owner for each logical stream.
//!
//! The ingress keeps a keyed loss ledger outside the data queue. Every pending
//! ledger entry becomes a typed `gap` row before the next row of the stream,
//! at a boundary, or at close. Gap rows never compete with a full data queue
//! for their existence: at worst they stay pending until the ingress tail.
//! Normal entries keep their row and byte budgets. The transport evicts the
//! oldest whole packet at capacity. Only the writer can confirm an append or flush.

use crate::package::diagnostics::cause::{IoFailure, technical_error};

use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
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
    outcome::{DroppedTotal, HealthKind, LossCount, LossEvidence, LossProducer, LossRange, LossReason, LossScope,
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

impl JournalError {
    fn for_reply(&self) -> Self {
        let source = self.source.as_ref().map(|cause| match cause.raw_os_error() {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::new(cause.kind(), IoFailure::new(cause)),
        });
        Self { stream: self.stream, step: self.step, source }
    }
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
    #[serde(default)]
    pub normal_entries_peak: usize,
    #[serde(default)]
    pub prepared_bytes_peak: usize,
    pub last_receipt: Option<SessionTimeUs>,
    pub last_data_receipt: Option<SessionTimeUs>,
    // Only needed to reconcile the producer prefix before final publication.
    #[serde(skip)]
    evicted_data: EvictedData,
}

#[derive(Debug, Default, Clone, Copy)]
struct EvictedData {
    count: u64,
    last: Option<SessionTimeUs>,
}

impl EvictedData {
    fn merge(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.last = self.last.max(other.last);
    }
}

impl StreamSummary {
    /// Only ordinary rows displaced after admission can explain a shorter prefix.
    /// Pre-admission drops, health reports and lifecycle batches cannot substitute for them.
    pub(crate) fn matches_queued(&self, count: u64, last: Option<SessionTimeUs>) -> bool {
        let lost = self.evicted_data;
        self.data_rows.checked_add(lost.count) == Some(count)
            && self.last_data_receipt.max(lost.last) == last
            && (lost.count == 0 || self.dropped_by_reason.get(&LossReason::QueueOverflow)
                .is_some_and(|total| total.gap_items >= lost.count))
    }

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

pub(crate) type FlushOutcome = Receiver<Result<(), JournalError>>;

pub(crate) enum FlushRequest<T = ()> {
    Queued(Receiver<Result<T, JournalError>>),
    Busy,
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

/// Capture reports are bounded over the entire attempt. The writer owns the receiver
/// through the final flush, including when the regular Context ingress exits early.
pub(crate) const MAX_CAPTURE_HEALTH: usize = 256;
type CaptureReport = (HealthRecord, Option<SessionTimeUs>);
pub(crate) type CaptureHealthReceiver = Receiver<CaptureReport>;

#[derive(Clone)]
pub(crate) struct CaptureHealthSender {
    send: SyncSender<CaptureReport>,
    // Admission lasts for the whole attempt, even after the journal drains.
    ordinary: Arc<concurrent_queue::ConcurrentQueue<()>>,
}

impl CaptureHealthSender {
    pub(crate) fn try_send(&self, report: CaptureReport) -> Result<(), mpsc::TrySendError<CaptureReport>> {
        // VideoLoss sends once per monitor and has its own reserved capacity.
        if report.0.kind != HealthKind::VideoFailure && self.ordinary.pop().is_err() {
            return Err(mpsc::TrySendError::Full(report));
        }
        self.send.try_send(report)
    }
}

pub(crate) fn capture_health_channel(monitor_count: usize) -> (CaptureHealthSender, CaptureHealthReceiver) {
    let (send, receive) = mpsc::sync_channel(MAX_CAPTURE_HEALTH + monitor_count);
    let ordinary = Arc::new(concurrent_queue::ConcurrentQueue::bounded(MAX_CAPTURE_HEALTH));
    for _ in 0..MAX_CAPTURE_HEALTH { ordinary.push(()).unwrap(); }
    (CaptureHealthSender { send, ordinary }, receive)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Submit {
    Queued,
    Dropped,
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
    bytes_held: Arc<AtomicUsize>,
}

impl Drop for QueuedRow {
    fn drop(&mut self) {
        self.bytes_held.fetch_sub(self.object.len(), Ordering::Relaxed);
    }
}

enum FlushReply {
    Notify(Box<dyn FnOnce() + Send>),
    Done(SyncSender<Result<(), JournalError>>),
}

fn complete_flush<T>(reply: SyncSender<Result<T, JournalError>>, result: Result<T, JournalError>) -> Result<(), JournalError> {
    match result {
        Ok(value) => { let _ = reply.try_send(Ok(value)); Ok(()) }
        Err(error) => {
            let _ = reply.try_send(Err(error.for_reply()));
            Err(error)
        }
    }
}

type StillsCorrection = Box<dyn FnOnce(JournalFile) -> Result<JournalFile, JournalError> + Send>;

pub(crate) struct EventLinks {
    pub senders: Vec<SyncSender<EventRef>>,
    pub wake: Arc<fifo::Wake>,
}

impl Drop for EventLinks {
    fn drop(&mut self) {
        // Eviction and writer failure also release rows waiting for a reference.
        self.senders.clear();
        self.wake.publish();
    }
}

enum Entry {
    Data(QueuedRow, Vec<OrdinaryLoss>, Option<EventLinks>),
    Boundary(SessionTimeUs, Vec<OrdinaryLoss>, Vec<(Box<[u8]>, RowTally)>),
    Gaps(SessionTimeUs, Vec<OrdinaryLoss>),
    Health(SessionTimeUs, Vec<OrdinaryLoss>, Box<[u8]>),
    Flush(Flush, SessionTimeUs, Vec<OrdinaryLoss>, FlushReply),
    CorrectStills(StillsCorrection),
}

/// Count displaced operations, independently of the rows and loss evidence they carry.
#[cfg(any(test, feature = "dev-log"))]
#[derive(Debug, Default, PartialEq, Eq)]
struct EvictedEntries {
    data: u64,
    boundary: u64,
    gaps: u64,
    health: u64,
    flush: u64,
    correct_stills: u64,
}

#[cfg(any(test, feature = "dev-log"))]
impl EvictedEntries {
    fn note(&mut self, entry: &Entry) {
        let count = match entry {
            Entry::Data(..) => &mut self.data,
            Entry::Boundary(..) => &mut self.boundary,
            Entry::Gaps(..) => &mut self.gaps,
            Entry::Health(..) => &mut self.health,
            Entry::Flush(..) => &mut self.flush,
            Entry::CorrectStills(..) => &mut self.correct_stills,
        };
        *count = count.saturating_add(1);
    }
}

impl Entry {
    fn account_eviction(&self, ledger: &mut BTreeMap<LedgerKey, OrdinaryLoss>, offered: &mut u64, evicted: &mut EvictedData) {
        let (gaps, rows) = match self {
            Entry::Data(row, gaps, _) => {
                evicted.merge(EvictedData { count: 1, last: Some(row.receipt) });
                (gaps, Some((row.receipt, 1)))
            }
            Entry::Boundary(at, gaps, rows) => (gaps, Some((*at, rows.len() as u64))),
            Entry::Health(at, gaps, _) => {
                // Health rows normally sit outside offered data. Include a lost one
                // when it becomes a counted overflow outcome.
                *offered = offered.saturating_add(1);
                (gaps, Some((*at, 1)))
            }
            Entry::Gaps(_, gaps) | Entry::Flush(_, _, gaps, _) => (gaps, None),
            Entry::CorrectStills(_) => return,
        };
        let mut retain = |loss: OrdinaryLoss| {
            ledger.entry((loss.reason, loss.producer))
                .and_modify(|previous| previous.merge(loss)).or_insert(loss);
        };
        for &gap in gaps { retain(gap); }
        if let Some((at, count)) = rows
            && let Some(count) = std::num::NonZeroU64::new(count) {
            retain(OrdinaryLoss { reason: LossReason::QueueOverflow, producer: None,
                count: LossCount::Known(count), range: LossRange { first_t_us: at,
                    last_t_us: at, source_seq: None, qpc: None } });
        }
    }

    fn required_operation(&self) -> Option<JournalStep> {
        match self {
            Self::CorrectStills(_) | Self::Flush(_, _, _, FlushReply::Notify(_)) => Some(self.step()),
            _ => None,
        }
    }

    /// The step a disconnected writer fails for this entry.
    fn step(&self) -> JournalStep {
        match self {
            Self::Flush(kind, ..) => kind.step(),
            Self::CorrectStills(_) => JournalStep::Rewrite,
            _ => JournalStep::Append,
        }
    }
}

struct EntryCredit(Arc<AtomicUsize>);

impl Drop for EntryCredit {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

struct QueuedEntry {
    entry: Entry,
    paused: bool,
    _credit: Option<EntryCredit>,
}

/// Writer-local packets and losses survive a Stills file replacement.
#[derive(Default)]
struct Admitted {
    #[cfg(any(test, feature = "dev-log"))]
    evictions: EvictedEntries,
    packets: VecDeque<QueuedEntry>,
    losses: BTreeMap<LedgerKey, OrdinaryLoss>,
    extra_offered: u64,
    evicted_data: EvictedData,
}

impl Admitted {
    fn receive(&mut self, pending: &mut fifo::Receiver<QueuedEntry>) -> Result<(), JournalStep> {
        for _ in 0..JOURNAL_CAPACITY {
            let Ok(packet) = pending.try_recv() else { break; };
            if self.packets.len() == JOURNAL_CAPACITY {
                let lost = self.packets.pop_front().expect("full journal FIFO");
                #[cfg(any(test, feature = "dev-log"))]
                self.evictions.note(&lost.entry);
                if let Some(step) = lost.entry.required_operation() { return Err(step); }
                lost.entry.account_eviction(&mut self.losses, &mut self.extra_offered, &mut self.evicted_data);
            }
            self.packets.push_back(packet);
        }
        Ok(())
    }

    fn attach_losses(&mut self, gaps: &mut Vec<OrdinaryLoss>) {
        if self.losses.is_empty() { return; }
        for loss in gaps.drain(..) {
            self.losses.entry((loss.reason, loss.producer))
                .and_modify(|previous| previous.merge(loss)).or_insert(loss);
        }
        gaps.extend(std::mem::take(&mut self.losses).into_values());
        gaps.sort_by_key(gap_order);
    }
}

#[derive(Default)]
struct QueuePeaks {
    normal_entries: AtomicUsize,
    prepared_bytes: AtomicUsize,
}

/// Ingress-side totals delivered to the writer once, when the ingress closes.
#[derive(Default)]
struct IngressTotals {
    evicted_data: EvictedData,
    offered: u64,
    suppressed: BTreeMap<SuppressionClass, u64>,
    sensitive: BTreeMap<LossReason, DroppedTotal>,
    paused_health: BTreeMap<HealthKind, u64>,
}

/// The single reserved message an ingress sends when it closes.
struct IngressTail {
    admission: Option<SessionTimeUs>,
    pending: Vec<OrdinaryLoss>,
    unreported_paused_health: BTreeMap<HealthKind, u64>,
    totals: IngressTotals,
}

/// How an entry may use the entry queue.
#[derive(Clone, Copy)]
enum Capacity {
    /// Within the normal entry limit; a full queue refuses the entry.
    Normal,
    /// Lifecycle entries in the room reserved above the data limit; a full
    /// reserve refuses the entry.
    Reserved,
}

/// Only the logical stream's receipt-order stage owns this endpoint.
/// It does not expose Clone or any file access.
pub(crate) struct JournalIngress {
    #[cfg(any(test, feature = "dev-log"))]
    evictions: EvictedEntries,
    stream: StreamId,
    entries: fifo::Sender<QueuedEntry>,
    normal_entries: Arc<AtomicUsize>,
    row_limit: usize,
    tail: SyncSender<IngressTail>,
    bytes_held: Arc<AtomicUsize>,
    byte_limit: usize,
    peaks: Arc<QueuePeaks>,
    /// The latest receipt this ingress admitted: a queued or dropped row, or a ledger admission.
    last_admission: Option<SessionTimeUs>,
    ledger: BTreeMap<LedgerKey, OrdinaryLoss>,
    totals: IngressTotals,
    /// Health counted, not written, while the controller holds a pause.
    paused: Option<BTreeMap<HealthKind, u64>>,
    sealed: Option<SessionTimeUs>,
}

impl JournalIngress {
    pub(crate) fn try_submit(&mut self, receipt: SessionTimeUs, value: Value) -> Result<Submit, JournalError> {
        self.submit(receipt, value, None)
    }

    pub(crate) fn submit(&mut self, receipt: SessionTimeUs, value: Value, confirmation: Option<EventLinks>) -> Result<Submit, JournalError> {
        self.totals.offered = self.totals.offered.saturating_add(1);
        let row = self.prepare(receipt, value)?;
        // A data row follows its pending gaps. While paused, pending gaps wait
        // for the resume rows (gate 4); they cover only receipts at or after the
        // pause cutoff, so a row admitted inside the pause keeps journal order.
        if let Some(row) = row {
            if self.queue_with_gaps(receipt, Capacity::Normal, |gaps| Entry::Data(row, gaps, confirmation))? {
                return Ok(Submit::Queued);
            }
        } else {
            self.offer_gap(receipt)?;
        }
        self.ledger_add(OrdinaryLoss {
            reason: LossReason::QueueOverflow, producer: None, count: LossCount::Known(std::num::NonZeroU64::MIN),
            range: LossRange { first_t_us: receipt, last_t_us: receipt, source_seq: None, qpc: None },
        }, receipt)?;
        Ok(Submit::Dropped)
    }

    /// Queue one entry in `room`. `false` means the room was full and the
    /// entry was dropped; a disconnected writer is an error.
    fn queue(&mut self, entry: Entry, room: Capacity) -> Result<bool, JournalError> {
        let step = entry.step();
        let credit = if matches!(room, Capacity::Normal) {
            let Ok(previous) = self.normal_entries.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < self.row_limit).then_some(count + 1)
            }) else { return Ok(false); };
            self.peaks.normal_entries.fetch_max(previous + 1, Ordering::Relaxed);
            Some(EntryCredit(Arc::clone(&self.normal_entries)))
        } else { None };
        let ledger = &mut self.ledger;
        let totals = &mut self.totals;
        match self.entries.send_counted(QueuedEntry { entry, paused: self.paused.is_some(), _credit: credit }, |lost| {
            #[cfg(any(test, feature = "dev-log"))]
            self.evictions.note(&lost.entry);
            lost.entry.account_eviction(ledger, &mut totals.offered, &mut totals.evicted_data);
            lost.entry.required_operation()
        }) {
            fifo::Delivery::Queued | fifo::Delivery::Evicted(None) => Ok(true),
            fifo::Delivery::Evicted(Some(step)) => Err(self.error(step, None)),
            fifo::Delivery::Closed => Err(self.error(step, None)),
        }
    }

    /// The single receipt owner queues a lifecycle batch in FIFO order using
    /// room reserved above the normal entry limit. No producer waits on IO.
    /// Pending gaps precede the batch unless the stream is paused; then they
    /// wait until after the resume rows (gate 4).
    pub(crate) fn submit_boundary(
        &mut self, receipt: SessionTimeUs, rows: impl IntoIterator<Item = Value>,
    ) -> Result<(), JournalError> {
        let mut encoded = Vec::new();
        let mut bytes = 0;
        for value in rows {
            let tally = RowTally::of(&value);
            let row = self.encode(receipt, value)?;
            if encoded.len() == MAX_BOUNDARY_ROWS || row.len() > MAX_BOUNDARY_BYTES - bytes {
                return Err(self.error(JournalStep::Encode, None));
            }
            bytes += row.len();
            encoded.push((row, tally));
        }
        if encoded.is_empty() { return Ok(()); }
        self.totals.offered = self.totals.offered.saturating_add(encoded.len() as u64);
        if !self.queue_with_gaps(receipt, Capacity::Reserved, |gaps| Entry::Boundary(receipt, gaps, encoded))? {
            return Err(self.error(JournalStep::Reserve, None));
        }
        Ok(())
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
        if !self.queue_with_gaps(receipt, Capacity::Reserved, |gaps| Entry::Health(receipt, gaps, row))? {
            return Err(self.error(JournalStep::Reserve, None));
        }
        Ok(())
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

    fn queue_with_gaps(&mut self, admission: SessionTimeUs, capacity: Capacity,
        packet: impl FnOnce(Vec<OrdinaryLoss>) -> Entry) -> Result<bool, JournalError> {
        if self.paused.is_some() || self.ledger.is_empty() {
            return self.queue(packet(Vec::new()), capacity);
        }
        self.check_order(admission)?;
        let previous = std::mem::take(&mut self.ledger);
        let mut gaps: Vec<_> = previous.values().copied().collect();
        gaps.sort_by_key(gap_order);
        let accepted = self.queue(packet(gaps), capacity)?;
        if accepted {
            self.last_admission = Some(admission);
        } else {
            self.ledger = previous;
        }
        Ok(accepted)
    }

    /// Emit every pending entry, in ascending first loss time, at one admission
    /// receipt. `false` means the normal or reserved room was full and the
    /// entries stay pending.
    fn emit_pending(&mut self, admission: SessionTimeUs, capacity: Capacity) -> Result<bool, JournalError> {
        if self.ledger.is_empty() { return Ok(true); }
        self.queue_with_gaps(admission, capacity, |gaps| Entry::Gaps(admission, gaps))
    }

    fn prepare(&mut self, receipt: SessionTimeUs, value: Value) -> Result<Option<QueuedRow>, JournalError> {
        let tally = RowTally::of(&value);
        let object = self.encode(receipt, value)?;
        if !self.reserve(object.len()) {
            return Ok(None);
        }
        Ok(Some(QueuedRow { receipt, object, tally, bytes_held: Arc::clone(&self.bytes_held) }))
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

    fn reserve(&self, bytes: usize) -> bool {
        let Ok(previous) = self.bytes_held.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            let updated = current.checked_add(bytes)?;
            (updated <= self.byte_limit).then_some(updated)
        }) else {
            return false;
        };
        self.peaks.prepared_bytes.fetch_max(previous + bytes, Ordering::Relaxed);
        true
    }

    /// Also called during an idle producer wake so a tail gap can be emitted
    /// when capacity reappears without waiting for another application event.
    /// While paused, pending entries wait for the resume rows.
    pub(crate) fn offer_gap(&mut self, admission: SessionTimeUs) -> Result<bool, JournalError> {
        if self.paused.is_some() { return Ok(true); }
        self.emit_pending(admission, Capacity::Normal)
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

    /// Enqueue a prefix flush without blocking. Busy means the caller can
    /// retry. Consuming the ingress always requests a final OS flush.
    pub(crate) fn try_flush(
        &mut self, kind: Flush, admission: SessionTimeUs,
    ) -> Result<FlushRequest, JournalError> {
        let (done, outcome) = mpsc::sync_channel(1);
        Ok(if self.queue_with_gaps(admission, Capacity::Normal, |gaps| Entry::Flush(kind, admission, gaps, FlushReply::Done(done)))? {
            FlushRequest::Queued(outcome)
        } else {
            FlushRequest::Busy
        })
    }

    pub(crate) fn flush_then(&mut self, kind: Flush, admission: SessionTimeUs, done: impl FnOnce() + Send + 'static)
        -> Result<(), JournalError> {
        self.queue_with_gaps(admission, Capacity::Reserved,
            |gaps| Entry::Flush(kind, admission, gaps, FlushReply::Notify(Box::new(done))))?;
        Ok(())
    }

    /// Queue the rewrite in append order. The writer reports any failure through its usual owner.
    pub(crate) fn correct_stills(&mut self, apply: impl FnOnce(JournalFile)
        -> Result<JournalFile, JournalError> + Send + 'static) -> Result<(), JournalError> {
        self.send_reserved(Entry::CorrectStills(Box::new(apply)))
    }

    /// Admissions are nondecreasing.
    fn check_order(&self, at: SessionTimeUs) -> Result<(), JournalError> {
        if self.last_admission.is_some_and(|last| at < last) {
            return Err(self.error(JournalStep::Order, None));
        }
        Ok(())
    }

    /// Queue a lifecycle entry in the room reserved above the data limit.
    fn send_reserved(&mut self, entry: Entry) -> Result<(), JournalError> {
        if !self.queue(entry, Capacity::Reserved)? {
            return Err(self.error(JournalStep::Reserve, None));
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
            admission, pending: self.ledger.values().copied().collect(), unreported_paused_health,
            totals: std::mem::take(&mut self.totals),
        };
        let _ = self.tail.try_send(tail);
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("journal", "stream={:?} transport_evictions={:?}", self.stream, self.evictions);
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

/// Entry and byte bounds of one stream's data queue.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JournalLimits {
    rows: usize,
    bytes: usize,
}

impl JournalLimits {
    /// REL-2 queue targets.
    pub(crate) fn for_stream(stream: StreamId) -> Self {
        let (rows, bytes) = match stream {
            StreamId::Input => (65_536, 8 * 1024 * 1024),
            StreamId::Context => (8_192, 8 * 1024 * 1024),
            StreamId::Frames => (8_192, 4 * 1024 * 1024),
            StreamId::Stills => (8_192, 2 * 1024 * 1024),
        };
        Self { rows, bytes }
    }
}

pub(crate) struct JournalOwner {
    stream: StreamId,
    final_rows: Option<fifo::Sender<Vec<FinalRow>>>,
    result: Receiver<Result<StreamSummary, JournalError>>,
    peaks: Arc<QueuePeaks>,
}

enum StreamPoll {
    Pending(Option<Instant>),
    Finished,
}

type StreamStep = Box<dyn FnMut(bool) -> StreamPoll + Send>;

#[derive(Default)]
pub(crate) struct JournalGroup {
    pub(crate) wake: Arc<fifo::Wake>,
    streams: Vec<StreamStep>,
    rotation: Option<fifo::Receiver<()>>,
}

impl JournalGroup {
    pub(crate) fn connect_rotation(&mut self) -> fifo::Sender<()> {
        let (send, receive) = fifo::channel_with_capacity(self.wake.clone(), 1);
        self.rotation = Some(receive);
        send
    }

    pub(crate) fn service(&mut self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let rotated = self.rotation.as_mut().is_some_and(|input| input.try_recv().is_ok());
        self.streams.retain_mut(|step| {
            let StreamPoll::Pending(deadline) = step(rotated) else { return false; };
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
        &mut self, stream: StreamId, path: PathBuf, limits: JournalLimits, on_failure: impl FnOnce(&JournalError) + Send + 'static,
    ) -> (JournalIngress, JournalOwner) {
        self.add_with_health(stream, path, limits, on_failure, |_| {}, None)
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
        self.streams.push(Box::new(move |_| {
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

    pub(crate) fn add_context(&mut self, path: PathBuf, limits: JournalLimits, receive: CaptureHealthReceiver,
        on_failure: impl FnOnce(&JournalError) + Send + 'static,
    ) -> (JournalIngress, JournalOwner) {
        self.add_with_health(StreamId::Context, path, limits, on_failure, |_| {}, Some(receive))
    }

    fn add_with_health(&mut self, stream: StreamId, path: PathBuf, limits: JournalLimits,
        on_failure: impl FnOnce(&JournalError) + Send + 'static, mut observe: impl FnMut(&mut JournalFile) + Send + 'static,
        incoming: Option<CaptureHealthReceiver>,
    ) -> (JournalIngress, JournalOwner) {
        let mut health = CaptureHealth { incoming, ..Default::default() };
        let JournalLimits { rows: row_limit, bytes: byte_limit } = limits;
        let (entries, mut pending) = fifo::channel_with_capacity(self.wake.clone(), JOURNAL_CAPACITY);
        let (tail, closed) = mpsc::sync_channel::<IngressTail>(1);
        let (final_rows, mut finals) = fifo::channel::<Vec<FinalRow>>(self.wake.clone());
        let final_rows = matches!(stream, StreamId::Context | StreamId::Input).then_some(final_rows);
        let (done, result) = mpsc::sync_channel(1);
        let mut path = Some(path);
        let mut file = None;
        let mut admitted = Admitted::default();
        let mut buffered = Instant::now();
        let mut disk = buffered;
        let mut awaiting_finals = false;
        let mut on_failure = Some(on_failure);
        self.streams.push(Box::new(move |rotated| {
            let step = (|| -> Result<StreamPoll, JournalError> {
                if let Some(path) = path.take() {
                    file = Some(JournalFile::create(stream, path)?);
                }
                if !awaiting_finals {
                    admitted.receive(&mut pending).map_err(|step| file.as_ref().expect("active journal").error(step, None))?;
                    // On rotation, synchronize the accepted prefix. New arrivals stay in the FIFO.
                    loop {
                        let journal = file.as_mut().expect("active journal");
                        match journal.service_entry(&mut health, &mut pending, &mut admitted, &mut buffered, &mut disk)? {
                            Service::Progress => (),
                            Service::Correct(apply) => {
                                file = Some(apply(file.take().expect("active Stills journal"))?);
                            }
                            Service::Idle if !rotated => return Ok(StreamPoll::Pending(Some((buffered + BUFFER_INTERVAL).min(disk + DISK_INTERVAL)))),
                            Service::Idle => (),
                            Service::Closed => {
                                let mut tail = closed.try_recv().map_err(|_| journal.error(JournalStep::Close, None))?;
                                admitted.attach_losses(&mut tail.pending);
                                tail.totals.offered = tail.totals.offered.saturating_add(admitted.extra_offered);
                                tail.totals.evicted_data.merge(admitted.evicted_data);
                                let cutoff = tail.admission;
                                journal.close(tail)?;
                                // Stop can seal a later prefix than the last data row.
                                if let Some(through) = cutoff {
                                    health.receive();
                                    health.write_through(journal, Some(through))?;
                                }
                                journal.flush(Flush::Os)?;
                                awaiting_finals = true;
                                break;
                            }
                        }
                        if !rotated { return Ok(StreamPoll::Pending(Some(Instant::now()))); }
                        if admitted.packets.is_empty() {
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
                    #[cfg(feature = "dev-log")]
                    crate::devlog::devlog!("journal", "stream={stream:?} transport={:?} writer_evictions={:?} pending={} finals={:?}",
                        pending.counts(), admitted.evictions, admitted.packets.len(), finals.counts());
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
        let peaks = Arc::new(QueuePeaks::default());
        let ingress = JournalIngress {
            #[cfg(any(test, feature = "dev-log"))]
            evictions: EvictedEntries::default(),
            stream, entries, normal_entries: Arc::default(), row_limit, tail, bytes_held: Arc::default(), byte_limit,
            peaks: Arc::clone(&peaks), last_admission: None, ledger: BTreeMap::new(), totals: IngressTotals::default(),
            paused: None, sealed: None,
        };
        (ingress, JournalOwner { stream, final_rows, result, peaks })
    }

}

impl JournalOwner {
    #[cfg(test)]
    pub(crate) fn spawn(stream: StreamId, path: PathBuf, limits: JournalLimits,
        on_failure: impl FnOnce(&JournalError) + Send + 'static) -> Result<(JournalIngress, Self), JournalError> {
        let mut group = JournalGroup::default();
        let pair = group.add(stream, path, limits, on_failure);
        std::thread::Builder::new().spawn(crate::devlog::inherit(move || group.finish()))
            .map_err(|source| JournalError { stream, step: JournalStep::Start, source: Some(source) })?;
        Ok(pair)
    }

    pub(crate) fn finish(self) -> Result<StreamSummary, JournalError> {
        self.finish_with(Vec::new())
    }

    /// Close the stream after its final rows; only Context and Input take them.
    pub(crate) fn finish_with(self, rows: Vec<FinalRow>) -> Result<StreamSummary, JournalError> {
        let Self { stream, final_rows, result, peaks } = self;
        if let Some(send) = &final_rows && !rows.is_empty() {
            // If the stream has failed, report once to the UI.
            send.send(rows);
        }
        drop(final_rows);
        let mut summary = result.recv().map_err(|_| JournalError { stream, step: JournalStep::Close, source: None })??;
        summary.normal_entries_peak = peaks.normal_entries.load(Ordering::Relaxed);
        summary.prepared_bytes_peak = peaks.prepared_bytes.load(Ordering::Relaxed);
        Ok(summary)
    }
}

pub(crate) struct JournalFile {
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
    Correct(StillsCorrection),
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
        Ok(Self { synced_rows: None, rewrite_version: 0, stream, path, file: BufWriter::new(file),
            summary: StreamSummary::default(), counts: RowCounts::default() })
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
        let summary = (|| -> Result<StreamSummary, JournalError> {
            check().map_err(|source| error(JournalStep::Rewrite, source))?;
            let mut rows = super::revocation::rows::Rows::prefix(&path, prefix.rows, prefix.bytes)
                .map_err(|source| error(JournalStep::Read, source))?;
            let mut output = super::revocation::rows::Writer::create(pending)
                .map_err(|source| error(JournalStep::Rewrite, source))?;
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
        })()?;
        let file = File::options().append(true).open(&path)
            .map_err(|source| error(JournalStep::Reopen, source))?;
        let counts = RowCounts::of(&summary);
        let rewrite_version = rewrite_version.checked_add(1).ok_or_else(|| error(JournalStep::Rewrite,
            technical_error(io::ErrorKind::InvalidData, "Journal rewrite version overflow")))?;
        Ok(Self { synced_rows: None, rewrite_version, stream, path, file: BufWriter::new(file), summary, counts })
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

    fn service_entry(&mut self, health: &mut CaptureHealth, pending: &mut fifo::Receiver<QueuedEntry>, admitted: &mut Admitted, buffered: &mut Instant, disk: &mut Instant)
        -> Result<Service, JournalError> {
        self.service_deadlines(buffered, disk, Some(health))?;
        let Some(packet) = admitted.packets.pop_front() else {
            return Ok(if pending.is_closed() && pending.is_empty() { Service::Closed } else { Service::Idle });
        };
        let QueuedEntry { mut entry, paused, _credit } = packet;
        if !paused && !admitted.losses.is_empty() {
            match &mut entry {
                Entry::Data(_, gaps, _) | Entry::Boundary(_, gaps, _) | Entry::Health(_, gaps, _)
                | Entry::Gaps(_, gaps) | Entry::Flush(_, _, gaps, _) => admitted.attach_losses(gaps),
                Entry::CorrectStills(_) => {}
            }
        }
        drop(_credit);
        health.receive();
        match entry {
            Entry::Data(row, gaps, confirmation) => {
                for gap in gaps { self.gap(row.receipt, gap)?; }
                health.write_through(self, Some(row.receipt))?;
                self.data(row.receipt, &row.object, &row.tally)?;
                if let Some(links) = confirmation {
                    let event = EventRef { stream: self.stream, seq: StreamSequence(self.summary.rows) };
                    for sender in &links.senders { let _ = sender.try_send(event); }
                }
            }
            Entry::Boundary(receipt, gaps, rows) => {
                for gap in gaps { self.gap(receipt, gap)?; }
                health.write_through(self, Some(receipt))?;
                for (mut row, tally) in rows {
                    health.resume_counts(self, &mut row)?;
                    self.data(receipt, &row, &tally)?;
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
            Entry::Flush(kind, admission, gaps, done) => {
                let result = gaps.into_iter().try_for_each(|gap| self.gap(admission, gap))
                    .and_then(|()| health.write_through(self, Some(admission)))
                    .and_then(|()| self.flush(kind));
                match done {
                    FlushReply::Notify(done) => { result?; done(); }
                    FlushReply::Done(reply) => complete_flush(reply, result)?,
                }
                *buffered = Instant::now();
                if matches!(kind, Flush::Os) {
                    *disk = *buffered;
                }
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
        let IngressTail { admission, mut pending, unreported_paused_health, totals } = closed;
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
        let IngressTotals { offered, suppressed, sensitive, paused_health, evicted_data } = totals;
        self.summary.evicted_data = evicted_data;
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
        self.append(Some(receipt), object)?;
        self.summary.data_rows += 1;
        self.summary.last_data_receipt = Some(receipt);
        self.counts.count_row(tally);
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

    fn append(&mut self, receipt: Option<SessionTimeUs>, object: &[u8]) -> Result<(), JournalError> {
        if receipt.zip(self.summary.last_receipt).is_some_and(|(received, previous)| received < previous) {
            return Err(self.error(JournalStep::Order, None));
        }
        let seq = self.summary.rows.checked_add(1).ok_or_else(|| self.error(JournalStep::Append, None))?;
        write!(self.file, "{{\"seq\":{seq},").and_then(|()| self.file.write_all(&object[1..]))
            .and_then(|()| self.file.write_all(b"\n"))
            .map_err(|source| self.error(JournalStep::Append, Some(source)))?;
        self.summary.rows = seq;
        self.summary.last_receipt = receipt.or(self.summary.last_receipt);
        Ok(())
    }

    pub(crate) fn flush(&mut self, kind: Flush) -> Result<(), JournalError> {
        let started = Instant::now();
        self.file.flush().map_err(|source| self.error(JournalStep::BufferedFlush, Some(source)))?;
        self.summary.buffered_flushes += 1;
        if matches!(kind, Flush::Os) {
            self.file.get_ref().sync_all().map_err(|source| self.error(JournalStep::OsFlush, Some(source)))?;
            self.synced_rows = Some(self.summary.rows);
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
    use std::{error::Error, fs, num::NonZeroU64};

    use super::*;
    use super::super::{journal_file, outcome::GapRecord};

    type TestResult = Result<(), Box<dyn Error>>;

    #[test]
    fn flush_reply_preserves_safe_json_facts() {
        let json = serde_json::from_value::<u64>(serde_json::json!("private row text")).unwrap_err();
        let original = JournalError { stream: StreamId::Input, step: JournalStep::Encode,
            source: Some(io::Error::other(json)) };
        let (send, receive) = mpsc::sync_channel(1);
        let owner = complete_flush::<()>(send, Err(original)).unwrap_err();
        let reply = receive.recv().unwrap().unwrap_err();
        let source = reply.source.unwrap();
        assert_eq!(IoFailure::new(&source), IoFailure::new(owner.source.as_ref().unwrap()));
        assert!(!source.to_string().contains("private row text"));
    }

    #[test]
    fn fifo_eviction_releases_row_bytes_and_closes_operation_replies() {
        let (send, mut receive) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        let bytes = Arc::new(AtomicUsize::new(2));
        let (reference, row_reply) = mpsc::sync_channel(1);
        let row = QueuedRow { receipt: at(1), object: Box::from(&b"{}"[..]), tally: RowTally::Plain,
            bytes_held: Arc::clone(&bytes) };
        let submit = |entry| send.send(QueuedEntry { entry, paused: false, _credit: None });
        submit(Entry::Data(row, Vec::new(), Some(EventLinks { senders: vec![reference], wake: Default::default() })));
        let (done, flush_reply) = mpsc::sync_channel(1);
        submit(Entry::Flush(Flush::Os, at(1), Vec::new(), FlushReply::Done(done)));
        for _ in 0..JOURNAL_CAPACITY { submit(Entry::Gaps(at(1), Vec::new())); }
        assert_eq!(bytes.load(Ordering::Relaxed), 0);
        assert!(matches!(row_reply.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        assert!(matches!(flush_reply.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        drop(send);
        for _ in 0..JOURNAL_CAPACITY { assert!(receive.try_recv().is_ok()); }
        assert!(receive.is_closed() && receive.is_empty());
    }

    #[test]
    fn writer_admits_a_new_batch_before_consuming_its_old_backlog() {
        let (send, mut pending) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        let bytes = Arc::new(AtomicUsize::new(0));
        let submit = |sequence: usize| {
            bytes.fetch_add(2, Ordering::Relaxed);
            let row = QueuedRow { receipt: at(sequence as i64), object: Box::from(&b"{}"[..]),
                tally: RowTally::Plain, bytes_held: Arc::clone(&bytes) };
            send.send(QueuedEntry { entry: Entry::Data(row, Vec::new(), None), paused: false, _credit: None });
        };
        let mut admitted = Admitted::default();
        for seq in 1..=JOURNAL_CAPACITY { submit(seq); }
        admitted.receive(&mut pending).unwrap();
        drop(admitted.packets.pop_front().unwrap());
        for seq in JOURNAL_CAPACITY + 1..=2 * JOURNAL_CAPACITY { submit(seq); }
        admitted.receive(&mut pending).unwrap();
        assert!(pending.is_empty());
        assert_eq!(admitted.evictions, EvictedEntries { data: (JOURNAL_CAPACITY - 1) as u64, ..Default::default() });
        assert_eq!(pending.counts().evicted, 0);
        assert_eq!(admitted.evicted_data.count, (JOURNAL_CAPACITY - 1) as u64);
        assert_eq!(admitted.evicted_data.last, Some(at(JOURNAL_CAPACITY as i64)));
        assert_eq!(bytes.load(Ordering::Relaxed), 2 * JOURNAL_CAPACITY);
        let mut gaps = Vec::new();
        admitted.attach_losses(&mut gaps);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].record().count, Some((JOURNAL_CAPACITY - 1) as u64));
        assert_eq!(gaps[0].range.first_t_us, at(2));
        assert_eq!(gaps[0].range.last_t_us, at(JOURNAL_CAPACITY as i64));
        for seq in JOURNAL_CAPACITY + 1..=2 * JOURNAL_CAPACITY {
            let Entry::Data(row, _, _) = admitted.packets.pop_front().unwrap().entry else { panic!("expected data") };
            assert_eq!(row.receipt, at(seq as i64));
        }
        assert_eq!(bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn writer_counts_displaced_operations_even_when_a_required_rewrite_fails() {
        let (send, mut pending) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        let submit = |entry| send.send(QueuedEntry { entry, paused: false, _credit: None });
        let (done, reply) = mpsc::sync_channel(1);
        submit(Entry::Flush(Flush::Os, at(1), Vec::new(), FlushReply::Done(done)));
        submit(Entry::CorrectStills(Box::new(|_| panic!("displaced rewrite ran"))));
        for _ in 2..JOURNAL_CAPACITY { submit(Entry::Gaps(at(1), Vec::new())); }
        let mut admitted = Admitted::default();
        admitted.receive(&mut pending).unwrap();
        for _ in 0..2 { submit(Entry::Gaps(at(2), Vec::new())); }
        assert_eq!(admitted.receive(&mut pending), Err(JournalStep::Rewrite));
        assert!(matches!(reply.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        assert_eq!(admitted.evictions, EvictedEntries { flush: 1, correct_stills: 1, ..Default::default() });
        assert_eq!(admitted.evicted_data.count, 0);
        assert_eq!(pending.counts().evicted, 0);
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
    fn rotation_syncs_queued_journal_rows_and_leaves_evidence_on_its_own_schedule() -> TestResult {
        let scratch = Scratch::new("rotation-journals")?;
        let mut group = JournalGroup::default();
        let rotation = group.connect_rotation();
        let mut streams = Vec::new();
        for stream in [StreamId::Input, StreamId::Context, StreamId::Stills] {
            let path = scratch.0.join(format!("{stream:?}.jsonl"));
            let (mut ingress, owner) = group.add(stream, path.clone(), JournalLimits::for_stream(stream), |e| panic!("{e}"));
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
        for (path, _, _) in &streams {
            assert_eq!(fs::read_to_string(path)?.lines().count(), 3);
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
            JournalLimits::for_stream(StreamId::Input), |error| panic!("{error}"));
        for n in 1..=3 {
            input.try_submit(at(n), serde_json::json!({"n": n}))?;
        }
        // One row buffered, two admitted. The last row is still in the ingress FIFO.
        let _ = group.service();
        input.try_submit(at(4), serde_json::json!({"n": 4}))?;
        rotation.send(());
        drop(input);
        let _ = group.service();
        let rows = fs::read_to_string(path)?;
        let order = rows.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["n"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(order, [1, 2, 3, 4]);
        drop(owner.final_rows.take());
        group.finish();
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
        let (mut input, owner) = group.add_with_health(StreamId::Input, path, JournalLimits::for_stream(StreamId::Input),
            move |error| { reported.send((error.stream, error.step)).unwrap(); },
            |journal| {
                // Buffering a small row succeeds; draining it to this handle fails.
                journal.file = BufWriter::new(File::open(&journal.path).unwrap());
            }, None);
        let stills_path = scratch.0.join("stills.jsonl");
        let (mut stills, _stills_owner) = group.add(StreamId::Stills, stills_path.clone(),
            JournalLimits::for_stream(StreamId::Stills), |e| panic!("{e}"));
        let _ = group.service();
        input.try_submit(at(1), serde_json::json!({"n": 1}))?;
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
    fn capture_health_quota_survives_drains_and_reserves_video_failures() {
        let (health, receive) = capture_health_channel(2);
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        let video = crate::package::finalize::video_failure_health(failure, MonitorId(1), at(10));
        let ordinary = HealthRecord { kind: HealthKind::EncoderCandidateRejected, ..video };
        let second = health.clone();
        for index in 0..MAX_CAPTURE_HEALTH {
            let sender = if index % 2 == 0 { &health } else { &second };
            sender.try_send((ordinary, None)).unwrap();
            assert!(receive.try_recv().is_ok());
        }
        assert!(second.try_send((ordinary, None)).is_err());
        health.try_send((video, None)).unwrap();
        second.try_send((HealthRecord { monitor: Some(MonitorId(2)), ..video }, Some(at(9)))).unwrap();
        assert_eq!(receive.try_iter().count(), 2);
    }

    #[test]
    fn idle_context_services_due_health_at_both_periodic_deadlines() -> TestResult {
        let scratch = Scratch::new("context-health-periodic")?;
        let path = scratch.0.join("context.jsonl");
        let mut writer = JournalFile::create(StreamId::Context, path.clone())?;
        let (send, receive) = capture_health_channel(3);
        let mut health = CaptureHealth { incoming: Some(receive), ..Default::default() };
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        let report = |monitor, time| crate::package::finalize::video_failure_health(failure, MonitorId(monitor), at(time));
        send.try_send((report(1, 11), None)).unwrap();
        send.try_send((report(2, 9), None)).unwrap();
        writer.data(at(10), br#"{"recv_t_us":10}"#, &RowTally::Plain)?;
        let mut disk = Instant::now();
        let mut buffered = disk - BUFFER_INTERVAL;
        writer.service_deadlines(&mut buffered, &mut disk, Some(&mut health))?;
        assert_eq!(fs::read_to_string(&path)?.lines().count(), 2);
        assert_eq!(writer.synced_rows(), None);
        send.try_send((report(3, 10), None)).unwrap();
        disk = Instant::now() - DISK_INTERVAL;
        writer.service_deadlines(&mut buffered, &mut disk, Some(&mut health))?;
        assert_eq!(writer.synced_rows(), Some(3));
        assert_eq!(health.ordinary.len(), 1);
        assert_eq!(health.ordinary.front().unwrap().detected, at(11));
        health.finish(&mut writer)?;
        assert_eq!(writer.finish()?.health_rows, 3);
        Ok(())
    }

    #[test]
    fn context_flush_includes_detected_health_through_its_boundary_once() -> TestResult {
        let scratch = Scratch::new("context-health-boundary")?;
        let path = scratch.0.join("context.jsonl");
        let mut group = JournalGroup::default();
        let rotation = group.connect_rotation();
        let (health, receive) = capture_health_channel(3);
        let (mut ingress, mut owner) = group.add_context(path.clone(),
            JournalLimits::for_stream(StreamId::Context), receive, |e| panic!("{e}"));
        let failure = Failure::new(crate::package::diagnostics::FailureComponent::Video, "fixture", None);
        for (monitor, time) in [(2, 11), (1, 10)] {
            let record = crate::package::finalize::video_failure_health(failure, MonitorId(monitor), at(time));
            health.try_send((record, None)).unwrap();
        }
        let FlushRequest::Queued(done) = ingress.try_flush(Flush::Os, at(10))? else { panic!("empty queue") };
        let _ = group.service();
        done.try_recv()??;
        let row: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        assert_eq!(row["detected_t_us"], 10);
        // An older detection arrives after the explicit flush. No new Context packet follows.
        let late = crate::package::finalize::video_failure_health(failure, MonitorId(3), at(9));
        health.try_send((late, None)).unwrap();
        rotation.send(());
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
        let (health, receive) = capture_health_channel(1);
        let (mut ingress, mut owner) = group.add_context(path.clone(),
            JournalLimits::for_stream(StreamId::Context), receive, |e| panic!("{e}"));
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
            let (health, receive) = capture_health_channel(2);
            let (ingress, mut owner) = group.add_context(path.clone(),
                JournalLimits::for_stream(StreamId::Context), receive, |e| panic!("{e}"));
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
    fn displaced_rows_and_their_attached_gaps_survive_in_the_loss_totals() -> TestResult {
        let scratch = Scratch::new("journal-transport-loss")?;
        let path = scratch.0.join("input.jsonl");
        let (mut ingress, owner) = JournalOwner::spawn(StreamId::Input, path.clone(),
            JournalLimits::for_stream(StreamId::Input), |_| {})?;
        let (entered, waiting) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        ingress.send_reserved(Entry::CorrectStills(Box::new(move |writer| {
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
        assert_eq!(summary.dropped, (2 * JOURNAL_CAPACITY + 3) as u64);
        assert_eq!(summary.offered, summary.data_rows + summary.dropped);
        let mut samples = Vec::new();
        let journal = fs::read_to_string(path)?;
        for line in journal.lines() {
            let row: Value = serde_json::from_str(line)?;
            if let Some(sample) = row["sample"].as_u64() { samples.push(sample); }
        }
        let last = (3 * JOURNAL_CAPACITY) as u64;
        assert!(summary.matches_queued(last, Some(at(last as i64))));
        assert!(!summary.matches_queued(last + 3, Some(at(last as i64))));
        assert!(!summary.matches_queued(last, Some(at(last as i64 + 1))));
        assert!(serde_json::to_value(&summary)?.get("evicted_data").is_none());
        assert_eq!(samples, ((2 * JOURNAL_CAPACITY) as u64 + 1..=last).collect::<Vec<_>>());
        let tail: Value = serde_json::from_str(journal.lines().last().expect("final loss row"))?;
        assert_eq!(tail["kind"], "gap");
        assert_eq!(tail["recv_t_us"].as_u64(), Some(last));
        let gap: GapRecord = serde_json::from_value(tail)?;
        assert_eq!(gap.reason, LossReason::QueueOverflow);
        assert_eq!(gap.last_recv_t_us, at((2 * JOURNAL_CAPACITY) as i64));
        Ok(())
    }

    #[test]
    fn stop_reconciles_producer_and_writer_evictions_once() -> TestResult {
        let scratch = Scratch::new("two-stage-prefix")?;
        let path = scratch.0.join("input.jsonl");
        let mut group = JournalGroup::default();
        let (mut ingress, mut owner) = group.add(StreamId::Input, path.clone(),
            JournalLimits::for_stream(StreamId::Input), |error| panic!("{error}"));
        let limit = JOURNAL_CAPACITY as i64;
        for seq in 1..=2 * limit + 1 {
            assert!(matches!(ingress.try_submit(at(seq), serde_json::json!({"sample": seq}))?, Submit::Queued));
            // One written row, then a full writer backlog minus one.
            if seq == limit { let _ = group.service(); }
        }
        // The producer FIFO displaced one row and the writer will displace the earlier backlog.
        assert_eq!(ingress.evictions, EvictedEntries { data: 1, ..Default::default() });
        ingress.seal(at(2 * limit + 1))?;
        drop(owner.final_rows.take());
        group.finish();
        let summary = owner.finish()?;
        assert_eq!(summary.data_rows, (limit + 1) as u64);
        assert_eq!(summary.dropped, limit as u64);
        assert_eq!(summary.outcome_total(), Some(summary.offered));
        assert!(summary.matches_queued((2 * limit + 1) as u64, Some(at(2 * limit + 1))));
        let rows = fs::read_to_string(path)?;
        let samples = rows.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|row| row["sample"].as_i64());
        assert!(samples.eq(std::iter::once(1).chain(limit + 2..=2 * limit + 1)));
        Ok(())
    }

    #[test]
    fn only_a_recorded_data_eviction_can_explain_the_missing_last_row() -> TestResult {
        let scratch = Scratch::new("queued-prefix")?;
        for boundary in [false, true] {
            let mut group = JournalGroup::default();
            let (mut ingress, mut owner) = group.add(StreamId::Context, scratch.0.join(format!("{boundary}.jsonl")),
                JournalLimits::for_stream(StreamId::Context), |error| panic!("{error}"));
            let row = serde_json::json!({"sample": 1});
            if boundary {
                ingress.submit_boundary(at(7), [row])?;
            } else {
                assert!(matches!(ingress.try_submit(at(7), row)?, Submit::Queued));
            }
            // Displace the last row without adding a newer data receipt.
            for _ in 0..JOURNAL_CAPACITY {
                ingress.send_reserved(Entry::Gaps(at(7), Vec::new()))?;
            }
            ingress.seal(at(7))?;
            drop(owner.final_rows.take());
            group.finish();
            let mut summary = owner.finish()?;
            assert_eq!(summary.data_rows, 0);
            assert_eq!(summary.dropped, 1);
            assert_eq!(summary.matches_queued(1, Some(at(7))), !boundary);
            summary.dropped_by_reason.clear();
            assert!(!summary.matches_queued(1, Some(at(7))));
        }
        Ok(())
    }

    #[test]
    fn sensitive_loss_never_gap_row() -> TestResult {
        let scratch = Scratch::new("journal-sensitive-loss")?;
        let path = scratch.0.join(journal_file(StreamId::Input));
        fs::create_dir_all(path.parent().expect("a journal directory"))?;
        let (mut ingress, owner) = JournalOwner::spawn(StreamId::Input, path.clone(), JournalLimits::for_stream(StreamId::Input), |_| {})?;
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
