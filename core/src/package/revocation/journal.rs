//! The existing bounded journal writer owns evidence IO. Ordering is an external
//! merge with bounded fan-in; neither callbacks nor repair retain all events.
use crate::package::diagnostics::cause::technical_error;

use std::{
    fs::{self, File}, io::{self, BufRead, BufReader, BufWriter, Read, Write}, path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, atomic::{AtomicBool, Ordering}},
    marker::PhantomData,
};
#[cfg(windows)]
use std::io::{Seek, SeekFrom};
use crate::protocol::{SessionTimeUs, StreamId};
use crate::package::journal::{JournalError, JournalIngress, JournalLimits, JournalOwner, Submit, Flush, FlushRequest, ReadablePrefix};
use super::timeline::{self, Evidence, Span};
use super::reconcile::{self, Observation};

pub(crate) trait Record: Clone + serde::Serialize + serde::de::DeserializeOwned {
    fn evidence(&self) -> &Evidence;
    fn evidence_mut(&mut self) -> &mut Evidence;
    fn valid_original(&self) -> bool { true }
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

enum SnapshotPrefix {
    Cached(ReadablePrefix),
    Flushing(std::sync::mpsc::Receiver<Result<ReadablePrefix, JournalError>>),
}

struct Ingress {
    writer: Option<JournalIngress>,
    revision: u64,
    last_receipt: Option<SessionTimeUs>,
    // Only successful OS-flush acknowledgements advance this watermark.
    durable_revision: Option<u64>,
    readable: Option<ReadablePrefix>,
    #[cfg(test)]
    snapshot_counts: (u64, u64), // queued flushes, reused prefixes
}
#[derive(Clone)]
pub(crate) struct Recorder<T: Record = Evidence> {
    path: PathBuf,
    ingress: Arc<Mutex<Ingress>>,
    failed: Arc<AtomicBool>,
    _record: PhantomData<T>,
}
impl<T: Record> Recorder<T> {
    /// Writer-confirmed accepted prefix for provisional staging only. The observer keeps
    /// appending; neither the queue wait nor disk IO holds its ingress lock.
    pub fn snapshot(&self, kind: Flush, check: &dyn Fn() -> io::Result<()>) -> io::Result<Provisional<T>> {
        use std::{sync::mpsc::RecvTimeoutError, time::Duration};
        let (revision, requested) = loop {
            check()?;
            check_open_failure(&self.failed)?;
            let requested = {
                let mut ingress = self.ingress.lock().unwrap_or_else(PoisonError::into_inner);
                let revision = ingress.revision;
                let receipt = ingress.last_receipt.unwrap_or(SessionTimeUs(0));
                if ingress.writer.is_none() {
                    return Err(technical_error(io::ErrorKind::Other, "The evidence ingress is closed"));
                }
                if let Some(prefix) = ingress.readable.filter(|prefix| prefix.rows == revision)
                    && (matches!(kind, Flush::Buffered) || ingress.durable_revision == Some(revision)) {
                    #[cfg(test)]
                    { ingress.snapshot_counts.1 += 1; }
                    Some((revision, SnapshotPrefix::Cached(prefix)))
                } else {
                    let writer = ingress.writer.as_mut().expect("open ingress checked under the same lock");
                    match writer.try_flush_prefix(kind, receipt).map_err(io::Error::other)? {
                        FlushRequest::Queued(outcome) => {
                            #[cfg(test)]
                            { ingress.snapshot_counts.0 += 1; }
                            Some((revision, SnapshotPrefix::Flushing(outcome)))
                        },
                        FlushRequest::Busy => None,
                    }
                }
            };
            if let Some(requested) = requested { break requested; }
            std::thread::park_timeout(Duration::from_millis(5));
        };
        let prefix = match requested {
            SnapshotPrefix::Cached(cached) => cached,
            SnapshotPrefix::Flushing(flushed) => loop {
                check()?;
                match flushed.recv_timeout(Duration::from_millis(5)) {
                    Ok(result) => break result.map_err(io::Error::other)?,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return Err(technical_error(io::ErrorKind::Other, "Evidence prefix flush disconnected")),
                }
            },
        };
        check()?;
        check_open_failure(&self.failed)?;
        if prefix.rows != revision {
            self.invalidate();
            return Err(technical_error(io::ErrorKind::InvalidData, "Evidence prefix disagrees with its accepted revision"));
        }
        let mut ingress = self.ingress.lock().unwrap_or_else(PoisonError::into_inner);
        if ingress.readable.is_none_or(|old| old.rows < revision) { ingress.readable = Some(prefix); }
        if matches!(kind, Flush::Os) {
            ingress.durable_revision = Some(ingress.durable_revision.map_or(revision, |old| old.max(revision)));
        }
        Ok(Provisional { bytes: prefix.bytes, records: Sealed { path: self.path.clone(), revision,
            failed: self.failed.clone(), _record: PhantomData } })
    }
    #[cfg(test)]
    pub(crate) fn snapshot_counts(&self) -> (u64, u64) {
        self.ingress.lock().unwrap_or_else(PoisonError::into_inner).snapshot_counts
    }
    pub fn failed(&self) -> bool { self.failed.load(Ordering::Acquire) }
    pub fn invalidate(&self) { self.failed.store(true, Ordering::Release); }
    pub fn append(&self, mut record: T) -> bool {
        let mut ingress = self.ingress.lock().unwrap_or_else(PoisonError::into_inner);
        let accepted = (|| {
            if !record.valid_original() { return None; }
            let evidence = record.evidence_mut();
            if self.failed() || !evidence.scope.valid() || evidence.settled_by.is_some()
                || evidence.bounds.earliest > evidence.bounds.latest { return None; }
            let revision = ingress.revision.checked_add(1)?;
            evidence.revision = revision;
            // Enqueue order is distinct from the original callback receipt,
            // retained in Evidence.received. The private envelope is monotonic.
            let receipt = ingress.last_receipt.map_or(evidence.received, |last| last.max(evidence.received));
            let mut value = serde_json::to_value(&record).ok()?;
            value["kind"] = "approval_evidence".into();
            let submitted = ingress.writer.as_mut()?.try_submit(receipt, value).ok()?;
            if submitted != Submit::Queued { return None; }
            ingress.revision = revision;
            ingress.last_receipt = Some(receipt);
            Some(())
        })().is_some();
        if !accepted { self.failed.store(true, Ordering::Release); }
        accepted
    }
}

pub(crate) struct Owner<T: Record = Evidence> {
    recorder: Recorder<T>,
    writer: JournalOwner,
    path: PathBuf,
}
impl<T: Record> Owner<T> {
    pub fn start(path: PathBuf, on_failure: impl FnOnce(&JournalError) + Send + 'static) -> Result<Self, JournalError> {
        let failed = Arc::new(AtomicBool::new(false));
        let failure = failed.clone();
        let (writer, owner) = JournalOwner::spawn(StreamId::Context, path.clone(),
            JournalLimits::for_stream(StreamId::Context), move |error| {
                failure.store(true, Ordering::Release); on_failure(error);
            })?;
        Ok(Self { recorder: Recorder { path: path.clone(), ingress: Arc::new(Mutex::new(Ingress {
            writer: Some(writer), revision: 0, last_receipt: None, durable_revision: None, readable: None,
            #[cfg(test)]
            snapshot_counts: (0, 0),
        })), failed, _record: PhantomData }, writer: owner, path })
    }
    pub fn recorder(&self) -> Recorder<T> { self.recorder.clone() }
    pub fn snapshot(&self, kind: Flush, check: &dyn Fn() -> io::Result<()>) -> io::Result<Provisional<T>> {
        self.recorder.snapshot(kind, check)
    }
    /// Call only after notification unhook/callback completion and all other
    /// evidence producers have ended. Taking the ingress rejects later writes.
    pub fn seal(self) -> io::Result<Sealed<T>> {
        let revision = {
            let mut ingress = self.recorder.ingress.lock().unwrap_or_else(PoisonError::into_inner);
            drop(ingress.writer.take());
            ingress.revision
        };
        let summary = self.writer.finish().map_err(io::Error::other)?;
        if self.recorder.failed() || summary.dropped != 0 || summary.data_rows != revision {
            return Err(technical_error(io::ErrorKind::Other, "The accepted foreground evidence journal is incomplete"));
        }
        Ok(Sealed { path: self.path, revision, failed: self.recorder.failed, _record: PhantomData })
    }
}

pub(crate) struct Sealed<T: Record = Evidence> { path: PathBuf, revision: u64, failed: Arc<AtomicBool>, _record: PhantomData<T> }
/// Cannot authorize final publication: later accepted records may change it.
pub(crate) struct Provisional<T: Record> { records: Sealed<T>, bytes: u64 }
impl<T: Record> Provisional<T> { pub(crate) fn revision(&self) -> u64 { self.records.revision } }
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
impl<T: Record> Sealed<T> {
    pub fn revision(&self) -> u64 { self.revision }
    pub fn check(&self) -> io::Result<()> { check_open_failure(&self.failed) }
}

pub(crate) struct Ordered { starts: PathBuf, ends: PathBuf, pub revision: u64, failed: Arc<AtomicBool>, source_failed: Option<Arc<AtomicBool>> }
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
            if raw.envelope.revision != revision || revision > self.revision || raw.envelope.settled_by.is_some() {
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

impl Sealed<Observation> {
    #[cfg(test)]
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
                if raw.envelope.revision != sequence || raw.envelope.settled_by.is_some() {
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
        check()?;
        check_open_failure(&self.failed)?;
        if File::open(&self.starts)?.metadata()?.len() != 0 { return Err(super::rows::invalid()); }
        Ok(Ordered { starts: self.starts.clone(), ends: self.starts.clone(), revision: 0,
            failed: self.failed.clone(), source_failed: None })
    }
    #[cfg(test)]
    pub fn resolve(&self, admission: u64, directory: &Path) -> io::Result<Ordered> {
        self.resolve_checked(admission, directory, &|| Ok(()))
    }
    pub fn resolve_checked(&self, admission: u64, directory: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<Ordered> {
        self.resolve_inner(admission, directory, check, true)
    }
    fn resolve_inner(&self, admission: u64, directory: &Path, check: &dyn Fn() -> io::Result<()>, durable: bool) -> io::Result<Ordered> {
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
        writer.flush()?; if durable { writer.get_ref().sync_all()?; } drop(writer);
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
pub(crate) struct Records<'a, T: serde::de::DeserializeOwned = Evidence> { checkpoint: &'a dyn Fn() -> io::Result<()>, reader: BufReader<File>, error: Option<io::Error>, _record: PhantomData<T> }
impl<'a, T: serde::de::DeserializeOwned> Records<'a, T> {
    #[cfg(test)]
    fn open(path: &Path) -> io::Result<Self> { Self::open_checked(path, &|| Ok(())) }
    pub(crate) fn open_checked(path: &Path, checkpoint: &'a dyn Fn() -> io::Result<()>) -> io::Result<Self> { checkpoint()?; Ok(Self { checkpoint, reader: BufReader::with_capacity(RECORD_BYTES as usize, File::open(path)?), error: None, _record: PhantomData }) }
    fn check(&mut self) -> io::Result<()> { self.error.take().map_or(Ok(()), Err) }
    #[cfg(windows)]
    pub(crate) fn position(&mut self) -> io::Result<u64> { self.reader.stream_position() }
    #[cfg(windows)]
    pub(crate) fn seek(&mut self, offset: u64) -> io::Result<()> {
        (self.checkpoint)()?; self.reader.seek(SeekFrom::Start(offset))?; Ok(())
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
    Original(u64), Derived { seal: u64, count: u64 },
    /// A partition of an already consecutively validated accepted raw delta.
    Projection { seal: u64, count: u64 },
}
fn sort<T: Record>(source: &Path, directory: &Path, label: &str, by_end: bool, validation: Validation, check: &dyn Fn() -> io::Result<()>) -> io::Result<PathBuf> {
    sort_with_flush::<T>(source, directory, label, by_end, validation, check, true)
}
fn sort_with_flush<T: Record>(source: &Path, directory: &Path, label: &str, by_end: bool,
    validation: Validation, check: &dyn Fn() -> io::Result<()>, durable: bool) -> io::Result<PathBuf> {
    let mut input = Records::<T>::open_checked(source, check)?;
    let expected = match validation { Validation::Original(revision) => revision, Validation::Derived { count, .. } | Validation::Projection { count, .. } => count };
    sort_input(directory, label, Some(expected), &|event: &T| key(event, by_end), &mut || input.read(),
        &mut |record, sequence| validate_record(record, sequence, validation), &mut || Ok(()), check, durable)
}
fn validate_record(record: &impl Record, read_revision: u64, validation: Validation) -> io::Result<()> {
    let event = record.evidence();
    let valid_revision = match validation {
        Validation::Original(revision) => event.revision == read_revision && event.revision <= revision
            && event.settled_by.is_none() && record.valid_original(),
        Validation::Projection { seal, .. } => event.revision != 0 && event.revision <= seal
            && event.settled_by.is_none() && record.valid_original(),
        Validation::Derived { seal, .. } => event.revision != 0 && event.revision <= seal
            && event.settled_by.is_none_or(|proof| proof != 0 && proof <= seal && event.bounds.earliest == event.bounds.latest),
    };
    if !valid_revision || !event.scope.valid() || event.bounds.earliest > event.bounds.latest {
        return Err(technical_error(io::ErrorKind::Other, "Invalid sealed foreground evidence sequence"));
    }
    Ok(())
}
/// The same bounded disk sorter, with a private metadata key and validator.
pub(crate) fn sort_keyed<T: serde::Serialize + serde::de::DeserializeOwned, K: Ord + Copy>(source: &Path,
    directory: &Path, label: &str, expected: u64, order: &dyn Fn(&T) -> K,
    validate: &mut dyn FnMut(&T, u64) -> io::Result<()>, read: &mut dyn FnMut() -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<PathBuf> {
    let mut input = Records::<T>::open_checked(source, check)?;
    sort_input(directory, label, Some(expected), order, &mut || input.read(), validate, read, check, true)
}
pub(crate) fn sort_input<T: serde::Serialize + serde::de::DeserializeOwned, K: Ord + Copy>(
    directory: &Path, label: &str, expected: Option<u64>, order: &dyn Fn(&T) -> K,
    next: &mut dyn FnMut() -> io::Result<Option<T>>, validate: &mut dyn FnMut(&T, u64) -> io::Result<()>,
    read: &mut dyn FnMut() -> io::Result<()>, check: &dyn Fn() -> io::Result<()>, durable: bool) -> io::Result<PathBuf> {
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
        chunk.sort_unstable_by_key(order);
        // A temporary run may span chunks if their sorted key ranges meet in order.
        // Overlapping ranges still go through the bounded merge below.
        if durable || last_key.is_none_or(|last| last > order(&chunk[0])) {
            output = Some(BufWriter::new(File::create_new(run(directory, label, 0, runs))?));
            runs = runs.checked_add(1).ok_or_else(|| technical_error(io::ErrorKind::Other, "Too many evidence runs"))?;
        }
        last_key = chunk.last().map(order);
        let writer = output.as_mut().expect("nonempty chunk has an output run");
        for event in chunk { check()?; write_row(writer, &event)?; }
        writer.flush()?;
    }
    drop(output);
    if expected.is_some_and(|count| read_revision != count) { return Err(technical_error(io::ErrorKind::Other, "Truncated sealed foreground evidence sequence")); }
    if runs == 0 { File::create_new(run(directory, label, 0, 0))?; runs = 1; }
    let mut pass = 0;
    while runs > 1 {
        let mut merged = 0;
        let mut first = 0;
        while first < runs {
            let end = first.saturating_add(MERGE_FAN_IN).min(runs);
            let paths = (first..end).map(|i| run(directory, label, pass, i)).collect::<Vec<_>>();
            merge_keyed_with_flush::<T, K>(&paths, &run(directory, label, pass + 1, merged), order, check, read, durable)?;
            for path in paths { fs::remove_file(path)?; }
            first = end; merged += 1;
        }
        runs = merged; pass += 1;
    }
    check()?;
    Ok(run(directory, label, pass, 0))
}

/// Reuse the same bounded merge for immutable incremental source runs.
fn merge_paths<T: Record>(paths: &[PathBuf], output: &Path, by_end: bool,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<u64> {
    merge_paths_observed::<T>(paths, output, by_end, check, &mut || Ok(()))
}
fn merge_paths_observed<T: Record>(paths: &[PathBuf], output: &Path, by_end: bool,
    check: &dyn Fn() -> io::Result<()>, read: &mut dyn FnMut() -> io::Result<()>) -> io::Result<u64> {
    merge_keyed(paths, output, &|event: &T| key(event, by_end), check, read)
}
fn merge_keyed<T: serde::Serialize + serde::de::DeserializeOwned, K: Ord + Copy>(paths: &[PathBuf], output: &Path,
    order: &dyn Fn(&T) -> K, check: &dyn Fn() -> io::Result<()>, read: &mut dyn FnMut() -> io::Result<()>) -> io::Result<u64> {
    merge_keyed_with_flush(paths, output, order, check, read, true)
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
