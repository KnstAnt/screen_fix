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
    thread::{self, JoinHandle},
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
const JOURNAL_CAPACITY: usize = 256;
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
    Done(SyncSender<Result<(), JournalError>>),
    Prefix(SyncSender<Result<ReadablePrefix, JournalError>>),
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

enum Entry {
    Data(QueuedRow, Vec<OrdinaryLoss>, Option<SyncSender<EventRef>>),
    Boundary(SessionTimeUs, Vec<OrdinaryLoss>, Vec<(Box<[u8]>, RowTally)>),
    Gaps(SessionTimeUs, Vec<OrdinaryLoss>),
    Health(SessionTimeUs, Vec<OrdinaryLoss>, Box<[u8]>),
    Flush(Flush, SessionTimeUs, Vec<OrdinaryLoss>, FlushReply),
    CorrectStills(StillsCorrection),
}

impl Entry {
    fn account_eviction(&self, ledger: &mut BTreeMap<LedgerKey, OrdinaryLoss>, offered: &mut u64) {
        let (gaps, rows) = match self {
            Entry::Data(row, gaps, _) => (gaps, Some((row.receipt, 1))),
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
    packets: VecDeque<QueuedEntry>,
    losses: BTreeMap<LedgerKey, OrdinaryLoss>,
    extra_offered: u64,
}

impl Admitted {
    fn receive(&mut self, pending: &mut fifo::Receiver<QueuedEntry>) {
        for _ in 0..JOURNAL_CAPACITY {
            let Ok(packet) = pending.try_recv() else { break; };
            if self.packets.len() == JOURNAL_CAPACITY {
                let lost = self.packets.pop_front().expect("full journal FIFO");
                lost.entry.account_eviction(&mut self.losses, &mut self.extra_offered);
            }
            self.packets.push_back(packet);
        }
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

    /// A dependent observation can retain this receipt until its input row
    /// has actually been assigned and appended by the sole writer.
    pub(crate) fn try_submit_confirmed(&mut self, receipt: SessionTimeUs, value: Value) -> Result<(Submit, Receiver<EventRef>), JournalError> {
        let (reply, confirmed) = mpsc::sync_channel(1);
        self.submit(receipt, value, Some(reply)).map(|submitted| (submitted, confirmed))
    }

    fn submit(&mut self, receipt: SessionTimeUs, value: Value, confirmation: Option<SyncSender<EventRef>>) -> Result<Submit, JournalError> {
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
        let offered = &mut self.totals.offered;
        match self.entries.send_counted(QueuedEntry { entry, paused: self.paused.is_some(), _credit: credit }, |lost| {
            lost.entry.account_eviction(ledger, offered);
        }) {
            fifo::Delivery::Queued | fifo::Delivery::Evicted(()) => Ok(true),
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
        self.queue_flush(kind, admission, FlushReply::Done)
    }

    pub(crate) fn try_flush_prefix(&mut self, kind: Flush, admission: SessionTimeUs)
        -> Result<FlushRequest<ReadablePrefix>, JournalError> {
        self.queue_flush(kind, admission, FlushReply::Prefix)
    }

    fn queue_flush<T>(&mut self, kind: Flush, admission: SessionTimeUs,
        reply: impl FnOnce(SyncSender<Result<T, JournalError>>) -> FlushReply,
    ) -> Result<FlushRequest<T>, JournalError> {
        let (done, outcome) = mpsc::sync_channel(1);
        Ok(if self.queue_with_gaps(admission, Capacity::Normal, |gaps| Entry::Flush(kind, admission, gaps, reply(done)))? {
            FlushRequest::Queued(outcome)
        } else {
            FlushRequest::Busy
        })
    }

    /// Only a non-capture worker can wait for this prefix.
    pub(crate) fn flush_wait(&mut self, kind: Flush, admission: SessionTimeUs) -> Result<(), JournalError> {
        let outcome = match self.try_flush(kind, admission)? {
            FlushRequest::Queued(outcome) => outcome,
            FlushRequest::Busy => {
                let (done, outcome) = mpsc::sync_channel(1);
                self.queue_with_gaps(admission, Capacity::Reserved, |gaps| Entry::Flush(kind, admission, gaps, FlushReply::Done(done)))?;
                outcome
            }
        };
        outcome.recv().map_err(|_| self.error(kind.step(), None))?
    }

    /// One received correction runs after earlier accepted entries on the same
    /// writer. Dropping its operation also drops its completion sender.
    pub(crate) fn correct_stills(&mut self, apply: impl FnOnce(JournalFile)
        -> Result<(JournalFile, std::collections::BTreeSet<String>), JournalError> + Send + 'static)
        -> Result<std::collections::BTreeSet<String>, JournalError> {
        let (done, outcome) = mpsc::sync_channel(1);
        self.send_reserved(Entry::CorrectStills(Box::new(move |writer| match apply(writer) {
            Ok((writer, references)) => {
                let _ = done.try_send(Ok(references));
                Ok(writer)
            }
            Err(error) => {
                let _ = done.try_send(Err(error.for_reply()));
                Err(error)
            }
        })))?;
        outcome.recv().map_err(|_| self.error(JournalStep::Rewrite, None))?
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
    final_rows: Option<SyncSender<Vec<FinalRow>>>,
    thread: JoinHandle<Result<StreamSummary, JournalError>>,
    peaks: Arc<QueuePeaks>,
}

impl JournalOwner {
    pub(crate) fn spawn(
        stream: StreamId, path: PathBuf, limits: JournalLimits, on_failure: impl FnOnce(&JournalError) + Send + 'static,
    ) -> Result<(JournalIngress, Self), JournalError> {
        let JournalLimits { rows: row_limit, bytes: byte_limit } = limits;
        let (entries, pending) = fifo::channel_with_capacity(Default::default(), JOURNAL_CAPACITY);
        let (tail, closed) = mpsc::sync_channel(1);
        let (final_rows, finals) = mpsc::sync_channel(1);
        let (final_rows, finals) = if matches!(stream, StreamId::Context | StreamId::Input) {
            (Some(final_rows), Some(finals))
        } else {
            (None, None)
        };
        let thread = thread::Builder::new().name(format!("{stream:?}-journal")).spawn(move || {
            let result = write_stream(stream, path, pending, closed, finals);
            if let Err(error) = &result {
                on_failure(error);
            }
            result
        }).map_err(|source| JournalError { stream, step: JournalStep::Start, source: Some(source) })?;
        let peaks = Arc::new(QueuePeaks::default());
        let ingress = JournalIngress {
            stream, entries, normal_entries: Arc::default(), row_limit, tail, bytes_held: Arc::default(), byte_limit,
            peaks: Arc::clone(&peaks), last_admission: None, ledger: BTreeMap::new(), totals: IngressTotals::default(),
            paused: None, sealed: None,
        };
        Ok((ingress, Self { stream, final_rows, thread, peaks }))
    }

    pub(crate) fn finish(self) -> Result<StreamSummary, JournalError> {
        self.finish_with(Vec::new())
    }

    /// Close the stream after its final rows; only Context and Input take them.
    pub(crate) fn finish_with(self, rows: Vec<FinalRow>) -> Result<StreamSummary, JournalError> {
        let Self { stream, final_rows, thread, peaks } = self;
        if let Some(send) = &final_rows && !rows.is_empty() {
            // If the stream has failed, report once to the UI.
            let _ = send.try_send(rows);
        }
        drop(final_rows);
        let mut summary = thread.join().map_err(|_| JournalError { stream, step: JournalStep::Close, source: None })??;
        summary.normal_entries_peak = peaks.normal_entries.load(Ordering::Relaxed);
        summary.prepared_bytes_peak = peaks.prepared_bytes.load(Ordering::Relaxed);
        Ok(summary)
    }
}

pub(crate) struct JournalFile {
    rewrite_version: u64,
    stream: StreamId,
    path: PathBuf,
    file: BufWriter<File>,
    /// The totals other than the row counts, which `counts` keeps.
    summary: StreamSummary,
    counts: RowCounts,
}

fn write_stream(
    stream: StreamId, path: PathBuf, mut pending: fifo::Receiver<QueuedEntry>, tail: Receiver<IngressTail>,
    finals: Option<Receiver<Vec<FinalRow>>>,
) -> Result<StreamSummary, JournalError> {
    let mut journal = JournalFile::create(stream, path)?;
    pending.bind();
    let mut admitted = Admitted::default();
    let mut buffered = Instant::now();
    let mut disk = buffered;
    let result = loop {
        match journal.drain(&mut pending, &mut admitted, &mut buffered, &mut disk) {
            Ok(Some(apply)) => journal = apply(journal)?,
            Ok(None) => break journal.finish_stream(tail, finals, admitted),
            Err(error) => break Err(error),
        }
    };
    crate::devlog::devlog!("journal", "stream={:?} transport={:?}", stream, pending.counts());
    // BufWriter's implicit drop must not attempt another write after failure.
    let _ = journal.file.into_parts();
    result
}

/// A complete read-visible prefix, not a disk-durability or delivery receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadablePrefix {
    pub rows: u64,
    pub bytes: u64,
}

impl JournalFile {
    pub(crate) fn create(stream: StreamId, path: PathBuf) -> Result<Self, JournalError> {
        let file = File::create_new(&path)
            .map_err(|source| JournalError { stream, step: JournalStep::Create, source: Some(source) })?;
        Ok(Self { rewrite_version: 0, stream, path, file: BufWriter::new(file),
            summary: StreamSummary::default(), counts: RowCounts::default() })
    }

    pub(crate) fn rewrite_version(&self) -> u64 { self.rewrite_version }

    /// The frames merge is itself the file owner: no second queue may detach
    /// a received media operation from the rows it writes.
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
    pub(crate) fn readable_prefix(&mut self) -> Result<ReadablePrefix, JournalError> {
        self.flush(Flush::Buffered)?;
        self.flushed_prefix()
    }

    fn flushed_prefix(&self) -> Result<ReadablePrefix, JournalError> {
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
        Ok(Self { rewrite_version, stream, path, file: BufWriter::new(file), summary, counts })
    }

    fn drain(&mut self, pending: &mut fifo::Receiver<QueuedEntry>, admitted: &mut Admitted, buffered: &mut Instant, disk: &mut Instant)
        -> Result<Option<StillsCorrection>, JournalError> {
        loop {
            admitted.receive(pending);
            let now = Instant::now();
            if now.duration_since(*disk) >= DISK_INTERVAL {
                self.flush(Flush::Os)?;
                *disk = Instant::now();
                *buffered = *disk;
            } else if now.duration_since(*buffered) >= BUFFER_INTERVAL {
                self.flush(Flush::Buffered)?;
                *buffered = Instant::now();
            }
            let Some(packet) = admitted.packets.pop_front() else {
                if pending.is_closed() && pending.is_empty() { return Ok(None); }
                let deadline = (*buffered + BUFFER_INTERVAL).min(*disk + DISK_INTERVAL);
                pending.wait(Some(deadline));
                continue;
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
            match entry {
                Entry::Data(row, gaps, confirmation) => {
                    for gap in gaps { self.gap(row.receipt, gap)?; }
                    self.data(row.receipt, &row.object, &row.tally)?;
                    if let Some(reply) = confirmation {
                        let _ = reply.try_send(EventRef { stream: self.stream, seq: StreamSequence(self.summary.rows) });
                    }
                }
                Entry::Boundary(receipt, gaps, rows) => {
                    for gap in gaps { self.gap(receipt, gap)?; }
                    for (row, tally) in rows {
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
                    self.append(Some(receipt), &row)?;
                    self.counts.count_health();
                }
                Entry::Flush(kind, admission, gaps, done) => {
                    let result = gaps.into_iter().try_for_each(|gap| self.gap(admission, gap))
                        .and_then(|()| self.flush(kind));
                    match done {
                        FlushReply::Done(reply) => complete_flush(reply, result)?,
                        FlushReply::Prefix(reply) => complete_flush(reply, result.and_then(|()| self.flushed_prefix()))?,
                    }
                    *buffered = Instant::now();
                    if matches!(kind, Flush::Os) {
                        *disk = *buffered;
                    }
                }
                Entry::CorrectStills(apply) => return Ok(Some(apply)),
            }
        }
    }

    fn finish_stream(&mut self, tail: Receiver<IngressTail>, finals: Option<Receiver<Vec<FinalRow>>>, mut admitted: Admitted)
        -> Result<StreamSummary, JournalError> {
        let mut closed = tail.recv().map_err(|_| self.error(JournalStep::Close, None))?;
        admitted.attach_losses(&mut closed.pending);
        closed.totals.offered = closed.totals.offered.saturating_add(admitted.extra_offered);
        self.close(closed)?;
        if let Some(receiver) = finals {
            self.flush(Flush::Os)?;
            let Ok(rows) = receiver.recv() else { return Ok(self.summary()) };
            for row in rows {
                self.final_row(row)?;
            }
        }
        self.flush(Flush::Os)?;
        Ok(self.summary())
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
            self.summary.os_flushes += 1;
            let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            self.summary.os_flush_max_us = self.summary.os_flush_max_us.max(elapsed);
        }
        Ok(())
    }

    fn error(&self, step: JournalStep, source: Option<io::Error>) -> JournalError {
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
        submit(Entry::Data(row, Vec::new(), Some(reference)));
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
        admitted.receive(&mut pending);
        drop(admitted.packets.pop_front().unwrap());
        for seq in JOURNAL_CAPACITY + 1..=2 * JOURNAL_CAPACITY { submit(seq); }
        admitted.receive(&mut pending);
        assert!(pending.is_empty());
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
