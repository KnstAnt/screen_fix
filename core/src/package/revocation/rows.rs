use crate::package::diagnostics::cause::technical_error;

use std::{fs::File, io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write}, path::Path};
use serde_json::Value;
use crate::package::journal::MAX_ROW_BYTES;

/// One independent read handle per append-only live PNG journal and attempt.
/// Keep no read-ahead between passes. Every use seeks to a committed boundary.
#[derive(Default)]
pub(crate) struct PngReader {
    opened: Option<(std::path::PathBuf, File)>,
    #[cfg(any(test, feature = "dev-log"))]
    opens: u64,
}
impl PngReader {
    pub(crate) fn file(&mut self, path: &Path) -> io::Result<&File> {
        if self.opened.is_none() {
            self.opened = Some((path.to_owned(), File::open(path)?));
            #[cfg(any(test, feature = "dev-log"))]
            { self.opens += 1; }
        }
        match &self.opened {
            Some((source, file)) if source == path => Ok(file),
            _ => Err(invalid()),
        }
    }
    #[cfg(any(test, feature = "dev-log"))]
    pub(crate) fn opens(&self) -> u64 { self.opens }
}

pub(crate) struct Rows<R = File> { input: BufReader<R>, bytes: Vec<u8>, sequence: u64, end: Option<(u64, u64)> }
impl Rows {
    pub(crate) const MAX_LINE_BYTES: u64 = MAX_ROW_BYTES as u64 + 32;
    pub fn open(path: &Path) -> io::Result<Self> { Ok(Self { input: BufReader::new(File::open(path)?), bytes: Vec::new(), sequence: 0, end: None }) }
    pub(crate) fn rewind_closed(&mut self) -> io::Result<()> {
        if self.end.is_some() { return Err(invalid()); }
        self.input.rewind()?;
        self.sequence = 0;
        Ok(())
    }
    /// Read only a complete prefix supplied by this journal's flushed owner.
    /// Later appends are deliberately outside this reader's view.
    pub fn prefix(path: &Path, sequence: u64, offset: u64) -> io::Result<Self> {
        let mut rows = Self::open(path)?;
        if offset > rows.input.get_ref().metadata()?.len() { return Err(invalid()); }
        rows.end = Some((sequence, offset));
        Ok(rows)
    }
    /// Resume only at an owner-acknowledged complete row boundary.
    pub fn resume_prefix(path: &Path, sequence: u64, offset: u64,
        end: crate::package::journal::ReadablePrefix) -> io::Result<Self> {
        if sequence > end.rows || offset > end.bytes { return Err(invalid()); }
        Self::resume_file(File::open(path)?, sequence, offset, end)
    }
    /// Sequence identities survive rewrite even when changed JSON has a different
    /// length. Locate the byte after a specific row without reading the whole prefix.
    pub fn after_sequence(path: &Path, sequence: u64, end: crate::package::journal::ReadablePrefix,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<u64> {
        check()?;
        if sequence > end.rows { return Err(invalid()); }
        if sequence == 0 { return Ok(0); }
        if sequence == end.rows { return Ok(end.bytes); }
        let mut input = BufReader::new(File::open(path)?);
        if input.get_ref().metadata()?.len() < end.bytes { return Err(invalid()); }
        let mut low = 0;
        let mut high = end.bytes;
        let limit = Self::MAX_LINE_BYTES;
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        while low < high {
            check()?;
            let middle = low + (high - low) / 2;
            let mut start = middle;
            // low and high are whole-line boundaries. Find the start of the
            // line containing middle even if the first line spans the midpoint.
            while start > low {
                check()?;
                let from = start.saturating_sub(chunk.len() as u64).max(low);
                let length = (start - from) as usize;
                input.seek(SeekFrom::Start(from))?;
                input.read_exact(&mut chunk[..length])?;
                if let Some(newline) = chunk[..length].iter().rposition(|byte| *byte == b'\n') {
                    start = from + newline as u64 + 1;
                    break;
                }
                start = from;
                if middle - start > limit { return Err(invalid()); }
            }
            input.seek(SeekFrom::Start(start))?;
            bytes.clear();
            (&mut input).take((high - start).min(limit + 1)).read_until(b'\n', &mut bytes)?;
            if bytes.len() as u64 > limit || bytes.last() != Some(&b'\n') { return Err(invalid()); }
            let after = start + bytes.len() as u64;
            let row: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            match row["seq"].as_u64().ok_or_else(invalid)?.cmp(&sequence) {
                std::cmp::Ordering::Less => low = after,
                std::cmp::Ordering::Greater => high = start,
                std::cmp::Ordering::Equal => return Ok(after),
            }
        }
        Err(invalid())
    }

}

impl<R: Read + Seek> Rows<R> {
    pub(crate) fn resume_file(file: R, sequence: u64, offset: u64,
        end: crate::package::journal::ReadablePrefix) -> io::Result<Self>
    where R: std::borrow::Borrow<File> {
        let source: &File = file.borrow();
        if sequence > end.rows || offset > end.bytes || end.bytes > source.metadata()?.len() {
            return Err(invalid());
        }
        let mut input = BufReader::new(file);
        input.seek(SeekFrom::Start(offset))?;
        Ok(Self { input, bytes: Vec::new(), sequence, end: Some((end.rows, end.bytes - offset)) })
    }

    pub fn last_size(&self) -> u64 { self.bytes.len() as u64 }
    #[cfg(all(test, feature = "dev-log"))]
    pub fn position(&mut self) -> io::Result<u64> { self.input.stream_position() }
    pub fn next(&mut self, check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Value>> {
        check()?; self.bytes.clear();
        let mut limit = MAX_ROW_BYTES as u64 + 33;
        if let Some((sequence, remaining)) = self.end {
            if self.sequence == sequence {
                if remaining != 0 { return Err(invalid()); }
                return Ok(None);
            }
            if self.sequence > sequence || remaining == 0 { return Err(invalid()); }
            limit = limit.min(remaining);
        }
        let size = (&mut self.input).take(limit).read_until(b'\n', &mut self.bytes)?;
        if size == 0 { return if self.end.is_some() { Err(invalid()) } else { Ok(None) }; }
        if size > MAX_ROW_BYTES + 32 || self.bytes.last() != Some(&b'\n') { return Err(invalid()); }
        if let Some((_, remaining)) = &mut self.end { *remaining -= size as u64; }
        let value: Value = serde_json::from_slice(&self.bytes).map_err(io::Error::other)?;
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        if value["seq"].as_u64() != Some(self.sequence) { return Err(invalid()); }
        Ok(Some(value))
    }
}
#[derive(Clone)]
pub(crate) struct JournalPaths {
    pub frames: std::path::PathBuf,
    pub stills: std::path::PathBuf,
}

/// Closed input stays authoritative until a row actually changes.
pub(crate) struct Rewrite<'a> {
    input: &'a Path,
    output: std::path::PathBuf,
    writer: Option<Writer>,
}
impl<'a> Rewrite<'a> {
    pub fn new(input: &'a Path, output: std::path::PathBuf) -> Self {
        Self { input, output, writer: None }
    }
    pub fn row(&mut self, row: &Value, offset: u64, changed: bool) -> io::Result<()> {
        if changed && self.writer.is_none() {
            let mut writer = Writer::create(&self.output)?;
            if io::copy(&mut File::open(self.input)?.take(offset), &mut writer.0)? != offset {
                return Err(invalid());
            }
            self.writer = Some(writer);
        }
        if let Some(writer) = &mut self.writer { writer.row(row)?; }
        Ok(())
    }
    pub fn finish(self, check: &dyn Fn() -> io::Result<()>) -> io::Result<std::path::PathBuf> {
        if let Some(writer) = self.writer {
            writer.finish(check)?;
            Ok(self.output)
        } else {
            check()?;
            Ok(self.input.to_owned())
        }
    }
}

pub(crate) struct Writer(BufWriter<File>);
impl Writer {
    pub fn create(path: &Path) -> io::Result<Self> { Ok(Self(BufWriter::new(File::create_new(path)?))) }
    pub fn row(&mut self, row: &Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(row).map_err(io::Error::other)?;
        if bytes.len() > MAX_ROW_BYTES { return Err(invalid()); }
        self.0.write_all(&bytes)?; self.0.write_all(b"\n")
    }
    pub fn finish(mut self, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        check()?; self.0.flush()?; self.0.get_ref().sync_all()?; check()
    }
}
pub(crate) fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "Invalid repair journal row") }

/// Recompute the same shared row tallies the normal journal owner and reader
/// use. Replacement keeps sequence and receipt, hence the ingress totals stay.
#[derive(Default)]
pub(crate) struct SummaryTally {
    counts: crate::package::row::RowCounts,
    rows: u64,
    receipt: Option<crate::protocol::SessionTimeUs>,
    gaps: u64,
    dropped: u64,
}

impl SummaryTally {
    pub(crate) fn record(&mut self, stream: crate::protocol::StreamId, row: Value) -> io::Result<()> {
        use crate::package::{row::RowKind, outcome::GapRecord};
        self.rows += 1;
        self.receipt = Some(crate::protocol::SessionTimeUs(row["recv_t_us"].as_i64().ok_or_else(invalid)?));
        if let Some(kind) = row["kind"].as_str().map(RowKind::parse) {
            self.counts.count_row(&kind.tally(&row));
            if kind == RowKind::Gap {
                let gap: GapRecord = serde_json::from_value(row).map_err(io::Error::other)?;
                self.dropped = self.dropped.checked_add(gap.count.unwrap_or(0)).ok_or_else(invalid)?;
                self.gaps += 1; self.counts.count_gap(&gap);
            } else if kind == RowKind::health(stream) && row.get("health").is_some() { self.counts.count_health(); }
        }
        Ok(())
    }

    pub(crate) fn finish(self, mut original: crate::package::journal::StreamSummary) -> io::Result<crate::package::journal::StreamSummary> {
        if self.rows != original.rows || self.receipt != original.last_receipt
            || self.gaps != original.gap_rows || self.dropped != original.dropped { return Err(invalid()); }
        self.counts.record_in(&mut original);
        Ok(original)
    }
}
