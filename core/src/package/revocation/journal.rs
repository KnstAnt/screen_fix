//! The existing bounded journal writer owns evidence IO. Ordering is an external
//! merge with bounded fan-in; neither callbacks nor repair retain all events.
use crate::package::diagnostics::cause::technical_error;

use std::{
    fs::{self, File}, io::{self, BufRead, BufReader, BufWriter, Read, Write}, path::{Path, PathBuf},
    sync::{Arc, mpsc, atomic::{AtomicBool, Ordering}},
    marker::PhantomData,
};
use crate::protocol::SessionTimeUs;
use screen_fix_native_observation::fifo;
#[cfg(test)]
use crate::protocol::StreamId;
use crate::package::journal::{JournalError, JournalGroup, JournalFile, JournalStep, StreamSummary, Flush, ReadablePrefix};
use super::timeline::{self, Evidence, Span};
use super::reconcile::{self, Observation};

pub(crate) trait JournalRecord: Send + 'static + Clone + serde::Serialize + serde::de::DeserializeOwned {
    fn valid_for_append(&self) -> bool;
    fn assign_revision(&mut self, revision: u64);
    fn receipt(&self) -> JournalReceipt;
}
pub(crate) enum JournalReceipt { Native(crate::protocol::QpcTick), Session(SessionTimeUs) }

pub(crate) trait Record: Send + 'static + Clone + serde::Serialize + serde::de::DeserializeOwned {
    fn evidence(&self) -> &Evidence;
    fn evidence_mut(&mut self) -> &mut Evidence;
    fn valid_original(&self) -> bool { true }
}
impl<T: Record> JournalRecord for T {
    fn valid_for_append(&self) -> bool {
        let event = self.evidence();
        self.valid_original() && event.scope.valid() && event.settled_by.is_none() && event.bounds.earliest <= event.bounds.latest
    }
    fn assign_revision(&mut self, revision: u64) { self.evidence_mut().revision = revision; }
    fn receipt(&self) -> JournalReceipt { JournalReceipt::Session(self.evidence().received) }
}
impl Record for Evidence {
    fn evidence(&self) -> &Evidence { self }
    fn evidence_mut(&mut self) -> &mut Evidence { self }
}
impl Record for Observation {
    fn evidence(&self) -> &Evidence { &self.evidence }
    fn evidence_mut(&mut self) -> &mut Evidence { &mut self.evidence }
    fn valid_original(&self) -> bool {
        self.valid_shape()
    }
}

#[path = "incremental.rs"]
pub(crate) mod incremental;

pub(crate) const CHUNK_RECORDS: usize = 1024;
const MERGE_FAN_IN: u64 = 16;
const RECORD_BYTES: u64 = 4096;

// Source evidence alone absorbs the larger burst. A visit still yields
// to the other journals and Frames after at most 256 FIFO commands.
const EVIDENCE_CAPACITY: usize = 10_000;
const EVIDENCE_BATCH: usize = 256;

// One reply per request. The live FIFO wakes its owner on both delivery
// and sender drop (including displacement of the request before service).
enum PrefixReply {
    Final(mpsc::SyncSender<ReadablePrefix>),
    Live(fifo::Sender<ReadablePrefix>),
}

enum Command<T> {
    Append(T),
    Prefix { kind: Flush, published: Option<ReadablePrefix>, reply: PrefixReply },
    #[cfg(test)]
    Inspect(mpsc::SyncSender<(Option<u64>, (u64, u64))>),
}

#[cfg(feature = "dev-log")]
type Queued<T> = (std::time::Instant, Command<T>);
#[cfg(not(feature = "dev-log"))]
type Queued<T> = Command<T>;

#[cfg(all(test, windows))]
pub(crate) fn report_raw_layout() {
    use super::raw::Raw;
    use std::mem::size_of;
    use screen_fix_native_observation::fifo::{Sender, Receiver};
    let (entry, shared, senders) = screen_fix_native_observation::fifo::layout_bytes::<Queued<Raw>>();
    println!("PERF_EVIDENCE_LAYOUT raw={} command={} queued={} timing_extra={} capacity={} batch={} queue_payload={} batch_payload=0 sender_handle={} receiver_handle={} shared={shared} senders={senders} allocator_overhead=NA_not_exposed",
        size_of::<Raw>(), size_of::<Command<Raw>>(), entry,
        entry - size_of::<Command<Raw>>(), EVIDENCE_CAPACITY, EVIDENCE_BATCH,
        EVIDENCE_CAPACITY * entry,
        size_of::<Sender<Queued<Raw>>>(), size_of::<Receiver<Queued<Raw>>>());
}

#[cfg(feature = "dev-log")]
impl<T> Command<T> {
    fn index(&self) -> usize {
        match self {
            Self::Append(_) => 0,
            Self::Prefix { .. } => 1,
            #[cfg(test)]
            Self::Inspect(_) => 2,
        }
    }
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct Writing {
    extracted: [u64; 3],
    max_age_us: [u128; 3],
    batches: u64,
    max_batch: usize,
    append_us: u128,
    prefix_us: u128,
    buffered_requests: u64,
    disk_requests: u64,
    reused: u64,
    unread_replies: u64,
    last: Option<std::time::Instant>,
}

#[cfg(feature = "dev-log")]
impl Writing {
    fn report(&mut self, file: &JournalFile, fifo: screen_fix_native_observation::fifo::Counts, final_batch: bool) {
        crate::devlog::devlog!("evidence_io",
            "final={final_batch} capacity={} initial_depth=0 depth={} peak={} merged=0 append_received={} append_age_max_us={} prefix_received={} prefix_age_max_us={} written_revision={} bytes={} synced_revision={:?} batches={} max_batch={} append_us={} prefix_us={} buffered_requests={} disk_requests={} reused={} unread_replies={}",
            fifo.capacity, fifo.depth, fifo.observed_peak, self.extracted[0], self.max_age_us[0],
            self.extracted[1], self.max_age_us[1], file.written_rows(), file.appended_bytes(),
            file.synced_rows(), self.batches, self.max_batch, self.append_us, self.prefix_us,
            self.buffered_requests, self.disk_requests, self.reused, self.unread_replies);
        self.last = Some(std::time::Instant::now());
    }
}

fn invalidate(failed: &AtomicBool, _reason: &'static str) {
    #[cfg(feature = "dev-log")]
    if !failed.swap(true, Ordering::Release) {
        crate::devlog::devlog!("evidence_invalid", "first_reason={_reason}");
    }
    #[cfg(not(feature = "dev-log"))]
    failed.store(true, Ordering::Release);
}

type HistoryService = Box<dyn FnMut(&mut JournalFile) -> bool + Send>;
#[derive(Clone)]
pub(crate) struct Recorder<T: JournalRecord = Evidence> {
    history: std::sync::mpsc::SyncSender<HistoryService>,
    pub(crate) wake: Arc<screen_fix_native_observation::fifo::Wake>,
    path: PathBuf,
    input: screen_fix_native_observation::fifo::Sender<Queued<T>>,
    failed: Arc<AtomicBool>,
}

impl<T: JournalRecord> Recorder<T> {
    pub(crate) fn service_history(&self, service: HistoryService) -> io::Result<()> {
        self.history.try_send(service).map_err(|_| io::Error::other("Evidence writer cannot accept history service"))?;
        self.wake.publish();
        Ok(())
    }

    pub(crate) fn written_prefix(&self, prefix: ReadablePrefix) -> io::Result<Provisional<T>> {
        check_open_failure(&self.failed)?;
        Ok(Provisional { bytes: prefix.bytes, records: Sealed { path: self.path.clone(), revision: prefix.rows,
            failed: self.failed.clone(), _record: PhantomData } })
    }

    pub fn snapshot(&self, kind: Flush, check: &dyn Fn() -> io::Result<()>) -> io::Result<Provisional<T>> {
        check()?;
        let (reply, result) = mpsc::sync_channel(1);
        self.request_prefix(kind, None, PrefixReply::Final(reply))?;
        let prefix = result.recv().map_err(|_| io::Error::other("Evidence prefix disconnected"))?;
        check()?;
        self.written_prefix(prefix)
    }

    fn send(&self, command: Command<T>) -> bool {
        #[cfg(feature = "dev-log")]
        let command = (std::time::Instant::now(), command);
        self.input.send_or_return(command, |_| ()).is_ok() && !self.failed()
    }

    fn request_prefix(&self, kind: Flush, published: Option<ReadablePrefix>, reply: PrefixReply) -> io::Result<()> {
        check_open_failure(&self.failed)?;
        if !self.send(Command::Prefix { kind, published, reply }) {
            return Err(io::Error::other("Evidence prefix request unavailable"));
        }
        Ok(())
    }

    pub(crate) fn live_snapshot(&self, published: Option<ReadablePrefix>, wake: &Arc<fifo::Wake>,
        check: impl Fn() -> io::Result<()>, deadline: impl Fn() -> Option<std::time::Instant>,
    ) -> io::Result<Provisional<T>> {
        check()?;
        let (reply, mut result) = fifo::channel_with_capacity(wake.clone(), 1);
        self.request_prefix(Flush::Buffered, published, PrefixReply::Live(reply))?;
        // Clear before checking state, never between the check and park.
        // Return a consumed shared notification to the outer owner loop.
        let mut consumed = false;
        let prefix = loop {
            consumed |= wake.take();
            let until = deadline();
            if let Err(error) = check().and_then(|_| check_open_failure(&self.failed)) {
                break Err(error);
            }
            if let Ok(value) = result.try_recv() { break Ok(value); }
            if result.is_drained() { break Err(io::Error::other("Evidence prefix disconnected")); }
            wake.wait(until);
        };
        if consumed { wake.publish(); }
        let prefix = prefix?;
        check()?;
        self.written_prefix(prefix)
    }

    #[cfg(test)]
    fn state(&self) -> (Option<u64>, (u64, u64)) {
        let (send, receive) = mpsc::sync_channel(1);
        assert!(self.send(Command::Inspect(send)));
        receive.recv().unwrap()
    }
    #[cfg(test)]
    pub(crate) fn snapshot_counts(&self) -> (u64, u64) { self.state().1 }
    pub fn failed(&self) -> bool { self.failed.load(Ordering::Acquire) }
    pub fn invalidate(&self) { invalidate(&self.failed, "producer"); }
    pub fn append(&self, record: T) -> bool {
        let valid = !self.failed() && record.valid_for_append();
        if valid && self.send(Command::Append(record)) { return true; }
        #[cfg(feature = "dev-log")]
        invalidate(&self.failed, if valid { "append_unavailable" } else { "invalid_append" });
        #[cfg(not(feature = "dev-log"))]
        self.invalidate();
        false
    }
}

pub(crate) struct Owner<T: JournalRecord = Evidence> {
    recorder: Recorder<T>,
    result: mpsc::Receiver<Result<StreamSummary, JournalError>>,
}
impl<T: JournalRecord> Drop for Owner<T> {
    fn drop(&mut self) { self.recorder.input.close(); }
}
impl<T: JournalRecord> Owner<T> {
    #[cfg(test)]
    pub fn start(path: PathBuf, on_failure: impl FnOnce(&JournalError) + Send + 'static) -> Result<Self, JournalError> {
        let mut group = JournalGroup::default();
        let owner = Self::in_group(&mut group, path, on_failure);
        std::thread::Builder::new().name("evidence-journal".into()).spawn(crate::devlog::inherit(move || group.finish()))
            .map_err(|source| JournalError { stream: StreamId::Context, step: JournalStep::Start, source: Some(source) })?;
        Ok(owner)
    }
    pub fn in_group(group: &mut JournalGroup, path: PathBuf,
        on_failure: impl FnOnce(&JournalError) + Send + 'static) -> Self {
        let failed = Arc::new(AtomicBool::new(false));
        let failure = failed.clone();
        let wake = group.wake.clone();
        let (input, mut commands) = screen_fix_native_observation::fifo::channel_with_capacity::<Queued<T>>(wake.clone(), EVIDENCE_CAPACITY);
        let (history, attachment) = mpsc::sync_channel::<HistoryService>(1);
        let mut service = None;
        let mut readable: Option<ReadablePrefix> = None;
        let mut last_session = None;
        let mut last_native = None;
        #[cfg(test)]
        let mut counts = (0, 0);
        #[cfg(feature = "dev-log")]
        let mut stats = Writing::default();
        let resume = wake.clone();
        let result = group.add_source(path.clone(), move |file| {
            #[cfg(feature = "dev-log")]
            let mut processed = 0;
            for _ in 0..EVIDENCE_BATCH {
                let Ok(command) = commands.try_recv() else { break; };
                #[cfg(feature = "dev-log")]
                let command = {
                    let (at, command) = command;
                    let i = command.index();
                    stats.extracted[i] += 1;
                    stats.max_age_us[i] = stats.max_age_us[i].max(at.elapsed().as_micros());
                    command
                };
                #[cfg(feature = "dev-log")]
                { processed += 1; }
                #[cfg(feature = "dev-log")]
                let started = std::time::Instant::now();
                match command {
                    Command::Append(mut record) => {
                        let revision = file.written_rows().checked_add(1).ok_or_else(|| file.error(JournalStep::Order, None))?;
                        record.assign_revision(revision);
                        let mut value = serde_json::to_value(&record)
                            .map_err(|e| file.error(JournalStep::Encode, Some(e.into())))?;
                        value["kind"] = "approval_evidence".into();
                        match record.receipt() {
                            JournalReceipt::Native(qpc) => {
                                let at = qpc.max(last_native.unwrap_or(qpc));
                                value["journal_qpc"] = at.0.into();
                                file.append_native_evidence(&value)?;
                                last_native = Some(at);
                            }
                            JournalReceipt::Session(received) => {
                                let at = received.max(last_session.unwrap_or(received));
                                file.append_verified(at, &mut value)?;
                                last_session = Some(at);
                            }
                        }
                        #[cfg(feature = "dev-log")]
                        { stats.append_us += started.elapsed().as_micros(); }
                    }
                    Command::Prefix { kind, published, reply } => {
                        let rows = file.written_rows();
                        let known = published.into_iter().chain(readable).find(|prefix| prefix.rows == rows);
                        let prefix = if file.synced_rows() == Some(rows) || (known.is_some() && matches!(kind, Flush::Buffered)) {
                            #[cfg(test)]
                            { counts.1 += 1; }
                            #[cfg(feature = "dev-log")]
                            { stats.reused += 1; }
                            match known {
                                Some(prefix) => prefix,
                                None => file.flushed_prefix()?,
                            }
                        } else {
                            file.flush(kind)?;
                            #[cfg(test)]
                            { counts.0 += 1; }
                            file.flushed_prefix()?
                        };
                        readable = Some(prefix);
                        let _delivered = match reply {
                            PrefixReply::Final(tx) => tx.try_send(prefix).is_ok(),
                            PrefixReply::Live(tx) => tx.send_or_return(prefix, |_| ()).is_ok(),
                        };
                        #[cfg(feature = "dev-log")]
                        {
                            stats.prefix_us += started.elapsed().as_micros();
                            stats.unread_replies += u64::from(!_delivered);
                            match kind {
                                Flush::Buffered => stats.buffered_requests += 1,
                                Flush::Os => stats.disk_requests += 1,
                            }
                        }
                    }
                    #[cfg(test)]
                    Command::Inspect(reply) => { let _ = reply.try_send((file.synced_rows(), counts)); }
                }
            }
            #[cfg(feature = "dev-log")]
            if processed != 0 {
                stats.batches += 1;
                stats.max_batch = stats.max_batch.max(processed);
            }
            if service.is_none() { service = attachment.try_recv().ok(); }
            if let Some(step) = &mut service && !step(file) { service = None; }
            // Observe closure before the tail, as in Receiver::is_drained.
            // A later enqueue/close publishes its own wake. Re-arm the same
            // owner latch for an existing tail, including after Stop.
            let closed = commands.is_closed();
            let pending = !commands.is_empty();
            if pending { resume.publish(); }
            let open = !closed || pending;
            #[cfg(feature = "dev-log")]
            if !open || stats.last.is_none_or(|at| at.elapsed().as_secs() >= 1) {
                stats.report(file, commands.counts(), !open);
            }
            Ok(open)
        }, move |error| {
            invalidate(&failure, "writer");
            crate::devlog::devlog!("evidence_io", "writer_failed step={:?}", error.step);
            on_failure(error);
        });
        Self { recorder: Recorder { history, wake, path, input, failed }, result }
    }
    pub fn recorder(&self) -> Recorder<T> { self.recorder.clone() }
    pub fn snapshot(&self, kind: Flush, check: &dyn Fn() -> io::Result<()>) -> io::Result<Provisional<T>> {
        self.recorder.snapshot(kind, check)
    }
    pub fn seal(self) -> io::Result<Sealed<T>> {
        self.recorder.input.close();
        crate::devlog::devlog!("evidence_seal", "phase=input_closed");
        let result = self.result.recv().map_err(io::Error::other).and_then(|result| result.map_err(io::Error::other));
        #[cfg(feature = "dev-log")]
        if result.is_err() { crate::devlog::devlog!("evidence_seal", "result=writer_error"); }
        let summary = result?;
        if self.recorder.failed() || summary.dropped != 0 || summary.data_rows != summary.rows || summary.offered != summary.rows {
            crate::devlog::devlog!("evidence_seal", "result=incomplete rows={} offered={} dropped={}", summary.rows, summary.offered, summary.dropped);
            return Err(technical_error(io::ErrorKind::Other, "The accepted foreground evidence journal is incomplete"));
        }
        crate::devlog::devlog!("evidence_seal", "result=ok revision={} buffered_flushes={} disk_syncs={} disk_max_us={}",
            summary.rows, summary.buffered_flushes, summary.os_flushes, summary.os_flush_max_us);
        Ok(Sealed { path: self.recorder.path.clone(), revision: summary.rows, failed: self.recorder.failed.clone(), _record: PhantomData })
    }
}

pub(crate) struct Sealed<T: JournalRecord = Evidence> { path: PathBuf, revision: u64, failed: Arc<AtomicBool>, _record: PhantomData<T> }
/// Cannot authorize final publication: later accepted records may change it.
pub(crate) struct Provisional<T: JournalRecord> { records: Sealed<T>, bytes: u64 }
impl<T: JournalRecord> Provisional<T> {
    pub(crate) fn revision(&self) -> u64 { self.records.revision }

    pub(crate) fn readable_prefix(&self) -> ReadablePrefix {
        ReadablePrefix { rows: self.revision(), bytes: self.bytes }
    }
}
impl Provisional<super::raw::Raw> {
    pub fn with_source<R>(&self, clock: crate::protocol::ClockOrigin, directory: &Path,
        check: &dyn Fn() -> io::Result<()>, work: impl FnOnce(SourceOrder) -> io::Result<R>) -> io::Result<R> {
        self.records.with_native_source(clock, Some(self.bytes), directory, check, work)
    }
    pub(crate) fn source_for_operation(&self, clock: crate::protocol::ClockOrigin, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<SourceOrder> {
        self.records.native_source(clock, Some(self.bytes), directory, check)
    }
    #[cfg(test)]
    pub fn normalize(&self, clock: crate::protocol::ClockOrigin, output: &Path,
        check: impl Fn() -> io::Result<()>) -> io::Result<Provisional<Observation>> {
        self.records.normalize_records(clock, output, check, Some(self.bytes)).map(|(records, bytes)| Provisional { records, bytes })
    }
}
#[cfg(test)]
impl Provisional<Observation> {
    pub fn sources_checked(&self, directory: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<SourceOrder> {
        self.records.sources_checked(directory, check)
    }
}
impl<T: JournalRecord> Sealed<T> {
    /// The owner appends only. After a successful seal, the same writer
    /// and complete prefix identify the exact input already processed.
    pub(crate) fn matches_prefix(&self, prefix: &Provisional<T>) -> io::Result<bool> {
        self.check()?;
        Ok(Arc::ptr_eq(&self.failed, &prefix.records.failed) && self.path == prefix.records.path
            && self.revision == prefix.revision() && std::fs::metadata(&self.path)?.len() == prefix.bytes)
    }
    #[cfg(feature = "dev-log")]
    pub(crate) fn source_bytes(&self) -> Option<u64> { std::fs::metadata(&self.path).ok().map(|m| m.len()) }
    pub fn revision(&self) -> u64 { self.revision }
    pub fn check(&self) -> io::Result<()> { check_open_failure(&self.failed) }
}

pub(crate) struct Ordered { starts: PathBuf, ends: PathBuf, pub revision: u64, failed: Arc<AtomicBool>, source_failed: Option<Arc<AtomicBool>> }
#[cfg(all(test, feature = "dev-log"))]
#[derive(Default, serde::Serialize)]
pub(crate) struct OrderMetrics {
    source_sorts: u64, start_sorts: u64, end_sorts: u64, other_sorts: u64,
    source_rows: u64, sort_rows: u64, merged_rows: u64, merge_passes: u64,
    sort_files: u64, sort_bytes: u64, sort_us: u128,
    resolved: u64, empty_source: u64, input_rows: u64, output_rows: u64,
    resolve_files: u64, resolve_bytes: u64,
    start_reused: u64, end_reused: u64, end_shared: u64,
    missing_bytes: u64, pub(crate) errors: u64,
}

#[derive(Clone)]
pub(crate) struct SourceOrder { starts: PathBuf, revision: u64, failed: Arc<AtomicBool> }

impl Sealed<super::raw::Raw> {
    pub fn with_source<R>(&self, clock: crate::protocol::ClockOrigin, directory: &Path,
        check: &dyn Fn() -> io::Result<()>, work: impl FnOnce(SourceOrder) -> io::Result<R>) -> io::Result<R> {
        self.with_native_source(clock, None, directory, check, work)
    }
    /// Convert one record at a time after the actual session origin is known.
    /// The raw append-only file remains the authoritative source provenance.
    #[cfg(test)]
    pub fn normalize(&self, clock: crate::protocol::ClockOrigin, output: &Path,
        check: impl Fn() -> io::Result<()>) -> io::Result<Sealed<Observation>> {
        self.normalize_records(clock, output, check, None).map(|(records, _)| records)
    }
    pub fn validate_native(&self, clock: crate::protocol::ClockOrigin,
        check: impl Fn() -> io::Result<()>) -> io::Result<()> {
        self.visit_normalized(clock, &check, None, |_| Ok(()))
    }
    fn visit_normalized(&self, clock: crate::protocol::ClockOrigin, check: &dyn Fn() -> io::Result<()>,
        prefix_end: Option<u64>, mut consume: impl FnMut(Observation) -> io::Result<()>) -> io::Result<()> {
        use std::io::Seek;
        check()?;
        check_open_failure(&self.failed)?;
        let mut input = Records::<super::raw::Raw>::open_checked(&self.path, check)?;
        let mut revision = 0_u64;
        // Read precisely the acknowledged prefix, not a moving EOF of the
        // still-open native journal. A final seal additionally proves EOF.
        while revision < self.revision {
            let Some(raw) = input.next() else {
                input.check()?;
                return Err(technical_error(io::ErrorKind::Other, "Truncated raw foreground evidence"));
            };
            check()?;
            revision = revision.checked_add(1).ok_or_else(|| technical_error(io::ErrorKind::Other, "Evidence revision overflow"))?;
            if raw.revision != revision || revision > self.revision {
                return Err(technical_error(io::ErrorKind::Other, "Invalid raw foreground evidence sequence"));
            }
            let record = raw.normalize(clock).ok_or_else(|| technical_error(io::ErrorKind::Other, "Invalid native foreground evidence"))?;
            consume(record)?;
        }
        if let Some(end) = prefix_end {
            if input.reader.stream_position()? != end { return Err(technical_error(io::ErrorKind::InvalidData, "Raw evidence prefix byte boundary mismatch")); }
        } else if input.next().is_some() {
            return Err(technical_error(io::ErrorKind::Other, "Foreground evidence exceeds its seal"));
        }
        input.check()?;
        if revision != self.revision { return Err(technical_error(io::ErrorKind::Other, "Truncated raw foreground evidence")); }
        check()?;
        check_open_failure(&self.failed)
    }
    #[cfg(test)]
    fn normalize_records(&self, clock: crate::protocol::ClockOrigin, output: &Path,
        check: impl Fn() -> io::Result<()>, prefix_end: Option<u64>) -> io::Result<(Sealed<Observation>, u64)> {
        use std::io::Seek;
        let mut writer = BufWriter::new(File::create_new(output)?);
        let result = (|| {
            self.visit_normalized(clock, &check, prefix_end, |record| write_row(&mut writer, &record))?;
            writer.flush()?; writer.get_ref().sync_all()?;
            check()?;
            check_open_failure(&self.failed)?;
            writer.stream_position()
        })();
        drop(writer);
        if result.is_err() { let _ = fs::remove_file(output); }
        let bytes = result?;
        Ok((Sealed { path: output.to_owned(), revision: self.revision, failed: self.failed.clone(), _record: PhantomData }, bytes))
    }
}

#[cfg(test)]
impl Sealed<Observation> {
    pub fn sources(&self, directory: &Path) -> io::Result<SourceOrder> {
        self.sources_checked(directory, &|| Ok(()))
    }
    pub fn sources_checked(&self, directory: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<SourceOrder> {
        check()?;
        check_open_failure(&self.failed)?;
        fs::create_dir_all(directory)?;
        let starts = sort::<Observation>(&self.path, directory, "source", false, Validation::Original(self.revision), check)?;
        check_open_failure(&self.failed)?;
        Ok(SourceOrder { starts, revision: self.revision, failed: self.failed.clone() })
    }
}
impl Sealed<super::raw::Raw> {
    /// Normalize into the existing source-sort chunks, then discard the source
    /// order once the current consumer has finished. The raw writer stays authoritative.
    fn with_native_source<R>(&self, clock: crate::protocol::ClockOrigin, prefix_end: Option<u64>,
        directory: &Path, check: &dyn Fn() -> io::Result<()>,
        work: impl FnOnce(SourceOrder) -> io::Result<R>) -> io::Result<R> {
        temporary(directory, || {
            let result = work(self.native_source(clock, prefix_end, directory, check)?)?;
            check()?;
            self.check()?;
            Ok(result)
        })
    }
    fn native_source(&self, clock: crate::protocol::ClockOrigin, prefix_end: Option<u64>,
        directory: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<SourceOrder> {
        use std::io::Seek;
        let checkpoint = || { check()?; self.check() };
        let mut rows = Records::<serde_json::Value>::open_checked(&self.path, &checkpoint)?;
        let mut sequence = 0u64;
        let starts = sort_input(directory, "source", Some(self.revision), &|record: &Observation| key(record, false),
            &mut || {
                if sequence == self.revision {
                    if let Some(end) = prefix_end {
                        if rows.reader.stream_position()? != end { return Err(super::rows::invalid()); }
                    } else if rows.read()?.is_some() { return Err(super::rows::invalid()); }
                    return Ok(None);
                }
                let row = rows.read()?.ok_or_else(super::rows::invalid)?;
                sequence += 1;
                if row["seq"].as_u64() != Some(sequence) { return Err(super::rows::invalid()); }
                let raw: super::raw::Raw = serde_json::from_value(row).map_err(io::Error::other)?;
                if raw.revision != sequence {
                    return Err(technical_error(io::ErrorKind::InvalidData, "Invalid native correction prefix revision"));
                }
                raw.normalize(clock).map(Some).ok_or_else(||
                    technical_error(io::ErrorKind::InvalidData, "Invalid native correction evidence"))
            }, &mut |_, _| Ok(()), &mut || Ok(()), &checkpoint, false)?;
        checkpoint()?;
        Ok(SourceOrder { starts, revision: self.revision, failed: self.failed.clone() })
    }
}
/// Cleanup never uses the cancellation checkpoint: even a cancelled operation
/// must release its private sort files. Keep the first operation error.
fn temporary<R>(directory: &Path, work: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
    fs::create_dir(directory)?;
    let result = work();
    let cleanup = fs::remove_dir_all(directory);
    match result { Err(error) => Err(error), Ok(value) => cleanup.map(|()| value) }
}
impl SourceOrder {
    pub fn revision(&self) -> u64 { self.revision }
    /// A single admission's existing reconciliation and start/end sorts live
    /// only while its current operation consumes bounded batches of decisions.
    pub(crate) fn with_resolved<R>(&self, admission: u64, directory: &Path,
        check: &dyn Fn() -> io::Result<()>, work: impl FnOnce(&Ordered) -> io::Result<R>) -> io::Result<R> {
        let consume = || work(&self.resolve_for_operation(admission, directory, check)?);
        if self.revision == 0 { consume() } else { temporary(directory, consume) }
    }
    /// The caller owns the sort workspace until the last batch of this admission.
    pub(crate) fn resolve_for_operation(&self, admission: u64, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Ordered> {
        if self.revision != 0 { return self.resolve_inner(admission, directory, check, false); }
        #[cfg(feature = "dev-log")]
        let completed = crate::platform::windows::order_span(false, 0);
        check()?;
        check_open_failure(&self.failed)?;
        if File::open(&self.starts)?.metadata()?.len() != 0 { return Err(super::rows::invalid()); }
        #[cfg(feature = "dev-log")]
        {
            completed();
            crate::devlog::devlog!("approval_repair", "action=resolve revision=0 reason=empty_source input_rows=0 output_rows=0 temporary_files=0 temporary_bytes=0");
            #[cfg(test)]
            crate::platform::windows::fixture_order(|m| m.empty_source += 1);
        }
        Ok(Ordered { starts: self.starts.clone(), ends: self.starts.clone(), revision: 0,
            failed: self.failed.clone(), source_failed: None })
    }
    #[cfg(test)]
    pub fn resolve(&self, admission: u64, directory: &Path) -> io::Result<Ordered> {
        self.resolve_checked(admission, directory, &|| Ok(()))
    }
    #[cfg(test)]
    pub fn resolve_checked(&self, admission: u64, directory: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<Ordered> {
        self.resolve_inner(admission, directory, check, true)
    }
    fn resolve_inner(&self, admission: u64, directory: &Path, check: &dyn Fn() -> io::Result<()>, durable: bool) -> io::Result<Ordered> {
        #[cfg(feature = "dev-log")]
        let completed = crate::platform::windows::order_span(false, self.revision);
        check()?;
        check_open_failure(&self.failed)?;
        fs::create_dir_all(directory)?;
        let path = directory.join("resolved.jsonl");
        let mut writer = BufWriter::new(File::create_new(&path)?);
        let mut input = Records::<Observation>::open_checked(&self.starts, check)?;
        let mut count = 0_u64;
        let mut all_points = true;
        let mut start_ordered = !durable;
        let mut end_ordered = !durable;
        let mut previous = None;
        let mut original_count = 0_u64;
        let mut original_overflow = false;
        let result = reconcile::resolve(admission, self.revision,
            input.by_ref().inspect(|_| match original_count.checked_add(1) {
                Some(next) => original_count = next,
                None => original_overflow = true,
            }).filter(|record| record.evidence.scope.applies(admission)), |evidence| {
                check()?;
                count = count.checked_add(1).ok_or_else(|| technical_error(io::ErrorKind::Other, "Too many resolved evidence records"))?;
                all_points &= evidence.bounds.earliest == evidence.bounds.latest;
                if start_ordered || end_ordered {
                    let keys = (key(&evidence, false), key(&evidence, true));
                    if let Some((start, end)) = previous {
                        start_ordered &= start <= keys.0;
                        end_ordered &= end <= keys.1;
                    }
                    previous = Some(keys);
                }
                write_row(&mut writer, &evidence)
            });
        input.check()?;
        result.map_err(|error| match error {
            reconcile::Error::Invalid(reason) => technical_error(io::ErrorKind::Other, match reason {
                reconcile::Invalid::Order => "Invalid foreground observations: Order",
                reconcile::Invalid::Scope => "Invalid foreground observations: Scope",
                reconcile::Invalid::Bounds => "Invalid foreground observations: Bounds",
                reconcile::Invalid::Revision => "Invalid foreground observations: Revision",
                reconcile::Invalid::Permission => "Invalid foreground observations: Permission",
                reconcile::Invalid::InconsistentSnapshots => "Invalid foreground observations: InconsistentSnapshots",
            }),
            reconcile::Error::Output(error) => error,
        })?;
        if original_overflow || original_count != self.revision {
            return Err(technical_error(io::ErrorKind::Other, "The sorted foreground source history is incomplete"));
        }
        writer.flush()?; if durable { writer.get_ref().sync_all()?; }
        #[cfg(feature = "dev-log")]
        let temporary_bytes = writer.get_ref().metadata().ok().map(|metadata| metadata.len());
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("approval_repair", "action=resolve revision={} input_rows={original_count} output_rows={count} temporary_files=1 temporary_bytes={temporary_bytes:?} start_reused={start_ordered} end_reused={end_ordered} end_shared={}",
            self.revision, !end_ordered && !durable && (count <= 1 || all_points));
        drop(writer);
        let validation = Validation::Derived { seal: self.revision, count };
        if start_ordered && end_ordered {
            // Neither sort will read the file. Verify its stored rows and count
            // before handing independent cursors to the timeline reducer.
            let mut rows = Records::<Evidence>::open_checked(&path, check)?;
            for sequence in 1..=count {
                let row = rows.read()?.ok_or_else(super::rows::invalid)?;
                validate_record(&row, sequence, validation)?;
            }
            if rows.read()?.is_some() { return Err(super::rows::invalid()); }
        }
        let starts = if start_ordered { path.clone() } else {
            sort_with_flush::<Evidence>(&path, directory, "resolved-start", false, validation, check, durable)?
        };
        // A singleton has only one order. For point observations both sort keys
        // are identical, including the settlement and revision tie breakers.
        let ends = if end_ordered {
            path.clone()
        } else if !durable && (count <= 1 || all_points) {
            starts.clone()
        } else {
            sort_with_flush::<Evidence>(&path, directory, "resolved-end", true, validation, check, durable)?
        };
        if !durable && starts != path && ends != path {
            fs::remove_file(path)?;
        }
        check_open_failure(&self.failed)?;
        #[cfg(feature = "dev-log")]
        {
            completed();
            #[cfg(test)]
            crate::platform::windows::fixture_order(|m| {
                m.resolved += 1;
                m.input_rows += original_count;
                m.output_rows += count;
                m.resolve_files += 1;
                m.resolve_bytes += temporary_bytes.unwrap_or_default();
                m.missing_bytes += u64::from(temporary_bytes.is_none());
                m.start_reused += u64::from(start_ordered);
                m.end_reused += u64::from(end_ordered);
                m.end_shared += u64::from(!end_ordered && ends == starts);
            });
        }
        Ok(Ordered { starts, ends, revision: self.revision, failed: self.failed.clone(), source_failed: None })
    }
}
impl Sealed<Evidence> {
    #[cfg(test)]
    pub fn order(&self, directory: &Path) -> io::Result<Ordered> {
        check_open_failure(&self.failed)?;
        fs::create_dir_all(directory)?;
        let starts = sort::<Evidence>(&self.path, directory, "start", false, Validation::Original(self.revision), &|| Ok(()))?;
        let ends = sort::<Evidence>(&self.path, directory, "end", true, Validation::Original(self.revision), &|| Ok(()))?;
        check_open_failure(&self.failed)?;
        Ok(Ordered { starts, ends, revision: self.revision, failed: self.failed.clone(), source_failed: None })
    }
}
impl Ordered {
    fn check(&self) -> io::Result<()> {
        check_open_failure(&self.failed)?;
        if let Some(failed) = &self.source_failed { check_open_failure(failed)?; }
        Ok(())
    }
    /// Output remains a temporary file until the entire pass and all three
    /// source reads succeeded. Callers must not use a partial file for deletion.
    #[cfg(test)]
    pub fn write_allowed(&self, admission: u64, epoch: Span, output: &Path) -> io::Result<()> {
        self.check()?;
        let mut writer = BufWriter::new(File::create_new(output)?);
        let result = (|| {
            self.emit_allowed(admission, epoch, |span| write_row(&mut writer, &span))?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            self.check()
        })();
        drop(writer);
        if result.is_err() { let _ = fs::remove_file(output); }
        result
    }

    pub(crate) fn same_allowed(&self, prior: &Self, admission: u64, span: Span,
        mut observe: impl FnMut(Span), check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        prior.with_run_cursor(admission, span, check, |next| {
            let mut same = true;
            self.emit_allowed_checked(admission, span, |run| {
                observe(run);
                same &= next()? == Some(run);
                Ok(())
            }, check)?;
            while next()?.is_some() { same = false; }
            Ok(same)
        })
    }
    #[cfg(test)]
    fn emit_allowed(&self, admission: u64, epoch: Span, emit: impl FnMut(Span) -> io::Result<()>) -> io::Result<()> {
        self.emit_allowed_checked(admission, epoch, emit, &|| Ok(()))
    }
    pub(super) fn emit_allowed_checked(&self, admission: u64, epoch: Span, mut emit: impl FnMut(Span) -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        self.with_run_cursor(admission, epoch, check, |next| {
            while let Some(run) = next()? { emit(run)?; }
            Ok(())
        })
    }
    pub(super) fn with_run_cursor<R>(&self, admission: u64, epoch: Span, check: &dyn Fn() -> io::Result<()>,
        work: impl FnOnce(&mut dyn FnMut() -> io::Result<Option<Span>>) -> io::Result<R>) -> io::Result<R> {
        let mut starts = Records::<Evidence>::open_checked(&self.starts, check)?;
        let mut ends = Records::<Evidence>::open_checked(&self.ends, check)?;
        let mut retired = Records::<Evidence>::open_checked(&self.ends, check)?;
        let invalid = |reason| technical_error(io::ErrorKind::Other, match reason {
            timeline::Invalid::EmptyEpoch => "Invalid foreground timeline: EmptyEpoch",
            timeline::Invalid::InvalidBounds => "Invalid foreground timeline: InvalidBounds",
            timeline::Invalid::WrongAdmission => "Invalid foreground timeline: WrongAdmission",
            timeline::Invalid::UnsealedRevision => "Invalid foreground timeline: UnsealedRevision",
            timeline::Invalid::UnorderedEvidence => "Invalid foreground timeline: UnorderedEvidence",
            timeline::Invalid::CandidateCount => "Invalid foreground timeline: CandidateCount",
        });
        let result = {
            let mut cursor = timeline::run_cursor(admission, epoch, self.revision,
                starts.by_ref().filter(|e| e.scope.applies(admission)),
                ends.by_ref().filter(|e| e.scope.applies(admission)),
                retired.by_ref().filter(|e| e.scope.applies(admission))).map_err(invalid)?;
            work(&mut || cursor().map_err(invalid))
        };
        starts.check()?; ends.check()?; retired.check()?;
        self.check()?;
        result
    }
}

fn check_open_failure(failed: &AtomicBool) -> io::Result<()> {
    if failed.load(Ordering::Acquire) { Err(technical_error(io::ErrorKind::Other, "Foreground evidence changed or failed after sealing")) }
    else { Ok(()) }
}

fn write_row(writer: &mut impl Write, value: &impl serde::Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(io::Error::other)?;
    writer.write_all(b"\n")
}

/// Errors remain observable after iterator exhaustion: callers check them
/// before accepting the staged result. Each allocation is bounded per record.
pub(crate) struct Records<'a, T: serde::de::DeserializeOwned = Evidence, R = File> { checkpoint: &'a dyn Fn() -> io::Result<()>, reader: BufReader<R>, error: Option<io::Error>, _record: PhantomData<T> }
impl<'a, T: serde::de::DeserializeOwned> Records<'a, T> {
    #[cfg(test)]
    fn open(path: &Path) -> io::Result<Self> { Self::open_checked(path, &|| Ok(())) }
    pub(crate) fn open_checked(path: &Path, checkpoint: &'a dyn Fn() -> io::Result<()>) -> io::Result<Self> { checkpoint()?; Ok(Self::from_reader(File::open(path)?, checkpoint)) }
    fn check(&mut self) -> io::Result<()> { self.error.take().map_or(Ok(()), Err) }
}
impl<'a, T: serde::de::DeserializeOwned, R: Read> Records<'a, T, R> {
    fn from_reader(reader: R, checkpoint: &'a dyn Fn() -> io::Result<()>) -> Self {
        Self { checkpoint, reader: BufReader::with_capacity(RECORD_BYTES as usize, reader), error: None, _record: PhantomData }
    }
    pub(crate) fn read(&mut self) -> io::Result<Option<T>> {
        (self.checkpoint)()?;
        let mut bytes = Vec::new();
        let read = (&mut self.reader).take(RECORD_BYTES + 1).read_until(b'\n', &mut bytes)?;
        if read == 0 { return Ok(None); }
        if read as u64 > RECORD_BYTES || bytes.last() != Some(&b'\n') {
            return Err(technical_error(io::ErrorKind::InvalidData, "Invalid foreground evidence record length"));
        }
        serde_json::from_slice(&bytes).map(Some).map_err(io::Error::other)
    }
}
impl<T: serde::de::DeserializeOwned> Iterator for Records<'_, T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        if self.error.is_some() { return None; }
        match self.read() { Ok(record) => record, Err(error) => { self.error = Some(error); None } }
    }
}
fn key(record: &impl Record, by_end: bool) -> (SessionTimeUs, SessionTimeUs, bool, u64) {
    let event = record.evidence();
    if by_end { (event.bounds.latest, event.bounds.earliest, event.settled_by.is_some(), event.revision) }
    else { (event.bounds.earliest, event.bounds.latest, event.settled_by.is_some(), event.revision) }
}
fn run(directory: &Path, label: &str, pass: u64, index: u64) -> PathBuf {
    directory.join(format!("{label}-{pass}-{index}.jsonl"))
}
#[derive(Clone, Copy)]
enum Validation {
    #[cfg(test)]
    Original(u64),
    Derived { seal: u64, count: u64 },
}
#[cfg(test)]
fn sort<T: Record>(source: &Path, directory: &Path, label: &str, by_end: bool, validation: Validation, check: &dyn Fn() -> io::Result<()>) -> io::Result<PathBuf> {
    sort_with_flush::<T>(source, directory, label, by_end, validation, check, true)
}
fn sort_with_flush<T: Record>(source: &Path, directory: &Path, label: &str, by_end: bool,
    validation: Validation, check: &dyn Fn() -> io::Result<()>, durable: bool) -> io::Result<PathBuf> {
    let mut input = Records::<T>::open_checked(source, check)?;
    let expected = match validation {
        #[cfg(test)]
        Validation::Original(revision) => revision,
        Validation::Derived { count, .. } => count,
    };
    sort_input(directory, label, Some(expected), &|event: &T| key(event, by_end), &mut || input.read(),
        &mut |record, sequence| validate_record(record, sequence, validation), &mut || Ok(()), check, durable)
}
fn validate_record(record: &impl Record, _read_revision: u64, validation: Validation) -> io::Result<()> {
    let event = record.evidence();
    let valid_revision = match validation {
        #[cfg(test)]
        Validation::Original(revision) => event.revision == _read_revision && event.revision <= revision
            && event.settled_by.is_none() && record.valid_original(),
        Validation::Derived { seal, .. } => event.revision != 0 && event.revision <= seal
            && event.settled_by.is_none_or(|proof| proof != 0 && proof <= seal && event.bounds.earliest == event.bounds.latest),
    };
    if !valid_revision || !event.scope.valid() || event.bounds.earliest > event.bounds.latest {
        return Err(technical_error(io::ErrorKind::Other, "Invalid sealed foreground evidence sequence"));
    }
    Ok(())
}
pub(crate) fn sort_input<T: serde::Serialize + serde::de::DeserializeOwned, K: Ord + Copy>(
    directory: &Path, label: &str, expected: Option<u64>, order: &dyn Fn(&T) -> K,
    next: &mut dyn FnMut() -> io::Result<Option<T>>, validate: &mut dyn FnMut(&T, u64) -> io::Result<()>,
    read: &mut dyn FnMut() -> io::Result<()>, check: &dyn Fn() -> io::Result<()>, durable: bool) -> io::Result<PathBuf> {
    #[cfg(feature = "dev-log")]
    let completed = crate::platform::windows::order_span(true, expected.unwrap_or_default());
    #[cfg(feature = "dev-log")]
    let (started, mut sort_us, mut merged_rows, mut bytes) =
        (std::time::Instant::now(), 0_u128, 0_u64, Some(0_u64));
    let mut runs = 0_u64;
    let mut read_revision = 0_u64;
    let mut output: Option<BufWriter<File>> = None;
    let mut last_key = None;
    loop {
        let mut chunk = Vec::new();
        while chunk.len() < CHUNK_RECORDS {
            let Some(record) = next()? else { break; };
            chunk.push(record);
        }
        if chunk.is_empty() { break; }
        for record in &chunk {
            read_revision = read_revision.checked_add(1).ok_or_else(|| technical_error(io::ErrorKind::Other, "Evidence revision overflow"))?;
            validate(record, read_revision)?; read()?;
        }
        #[cfg(feature = "dev-log")]
        let sort_start = std::time::Instant::now();
        chunk.sort_unstable_by_key(order);
        #[cfg(feature = "dev-log")]
        { sort_us += sort_start.elapsed().as_micros(); }
        // A temporary run may span chunks if their sorted key ranges meet in order.
        // Overlapping ranges still go through the bounded merge below.
        if durable || last_key.is_none_or(|last| last > order(&chunk[0])) {
            #[cfg(feature = "dev-log")]
            if let Some(writer) = &output {
                bytes = bytes.and_then(|sum| sum.checked_add(writer.get_ref().metadata().ok()?.len()));
            }
            output = Some(BufWriter::new(File::create_new(run(directory, label, 0, runs))?));
            runs = runs.checked_add(1).ok_or_else(|| technical_error(io::ErrorKind::Other, "Too many evidence runs"))?;
        }
        last_key = chunk.last().map(order);
        let writer = output.as_mut().expect("nonempty chunk has an output run");
        for event in chunk { check()?; write_row(writer, &event)?; }
        writer.flush()?;
    }
    #[cfg(feature = "dev-log")]
    if let Some(writer) = &output {
        bytes = bytes.and_then(|sum| sum.checked_add(writer.get_ref().metadata().ok()?.len()));
    }
    drop(output);
    if expected.is_some_and(|count| read_revision != count) { return Err(technical_error(io::ErrorKind::Other, "Truncated sealed foreground evidence sequence")); }
    if runs == 0 { File::create_new(run(directory, label, 0, 0))?; runs = 1; }
    #[cfg(feature = "dev-log")]
    let mut temporary_files = runs;
    let mut pass = 0;
    while runs > 1 {
        let mut merged = 0;
        let mut first = 0;
        while first < runs {
            let end = first.saturating_add(MERGE_FAN_IN).min(runs);
            let paths = (first..end).map(|i| run(directory, label, pass, i)).collect::<Vec<_>>();
            let target = run(directory, label, pass + 1, merged);
            let _count = merge_keyed_with_flush::<T, K>(&paths, &target, order, check, read, durable)?;
            #[cfg(feature = "dev-log")]
            {
                merged_rows += _count;
                temporary_files += 1;
                bytes = bytes.and_then(|sum| sum.checked_add(fs::metadata(&target).ok()?.len()));
            }
            for path in paths { fs::remove_file(path)?; }
            first = end; merged += 1;
        }
        runs = merged; pass += 1;
    }
    check()?;
    #[cfg(feature = "dev-log")]
    completed();
    #[cfg(all(test, feature = "dev-log"))]
    crate::platform::windows::fixture_order(|m| {
        match label {
            "source" => { m.source_sorts += 1; m.source_rows += read_revision; }
            "resolved-start" => m.start_sorts += 1,
            "resolved-end" => m.end_sorts += 1,
            _ => m.other_sorts += 1,
        }
        m.sort_rows += read_revision;
        m.merged_rows += merged_rows;
        m.merge_passes += pass as u64;
        m.sort_files += temporary_files;
        m.sort_bytes += bytes.unwrap_or_default();
        m.missing_bytes += u64::from(bytes.is_none());
        m.sort_us += sort_us;
    });
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("approval_repair", "action=sort kind={label} rows={read_revision} merged_rows={merged_rows} passes={pass} temporary_files={temporary_files} temporary_bytes={bytes:?} sort_us={sort_us} elapsed_us={}", started.elapsed().as_micros());
    Ok(run(directory, label, pass, 0))
}

fn merge_keyed_with_flush<T: serde::Serialize + serde::de::DeserializeOwned, K: Ord + Copy>(paths: &[PathBuf], output: &Path,
    order: &dyn Fn(&T) -> K, check: &dyn Fn() -> io::Result<()>, read: &mut dyn FnMut() -> io::Result<()>,
    durable: bool) -> io::Result<u64> {
    if paths.is_empty() || paths.len() > MERGE_FAN_IN as usize {
        return Err(technical_error(io::ErrorKind::InvalidData, "Invalid evidence merge fan-in"));
    }
    let mut readers = paths.iter().map(|path| Records::<T>::open_checked(path, check)).collect::<io::Result<Vec<_>>>()?;
    let mut heads = Vec::with_capacity(readers.len());
    for reader in &mut readers {
        let head = reader.next(); reader.check()?;
        if head.is_some() { read()?; }
        heads.push(head);
    }
    let mut output = BufWriter::new(File::create_new(output)?);
    let mut count = 0_u64;
    while let Some(index) = heads.iter().enumerate().filter_map(|(i, event)| event.as_ref().map(|e| (i, order(e))))
        .min_by_key(|(_, key)| *key).map(|(i, _)| i) {
        check()?;
        write_row(&mut output, &heads[index].take().unwrap())?;
        count = count.checked_add(1).ok_or_else(|| technical_error(io::ErrorKind::Other, "Evidence merge count overflow"))?;
        heads[index] = readers[index].next(); readers[index].check()?;
        if heads[index].is_some() { read()?; }
    }
    for reader in &mut readers { reader.check()?; }
    output.flush()?; if durable { output.get_ref().sync_all()?; }
    Ok(count)
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
