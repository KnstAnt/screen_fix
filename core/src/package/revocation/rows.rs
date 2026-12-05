use crate::package::diagnostics::cause::technical_error;

use std::{fs::File, io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write}, path::Path};
use serde_json::Value;
use crate::package::journal::MAX_ROW_BYTES;
pub(crate) struct Rows { input: BufReader<File>, bytes: Vec<u8>, sequence: u64 }
impl Rows {
    pub fn open(path: &Path) -> io::Result<Self> { Ok(Self { input: BufReader::new(File::open(path)?), bytes: Vec::new(), sequence: 0 }) }
    /// Resume only at an owner-acknowledged complete row boundary.
    pub fn resume(path: &Path, sequence: u64, offset: u64) -> io::Result<Self> {
        let mut rows = Self::open(path)?;
        if offset > rows.input.get_ref().metadata()?.len() { return Err(invalid()); }
        rows.input.seek(SeekFrom::Start(offset))?;
        rows.sequence = sequence;
        Ok(rows)
    }
    pub fn position(&mut self) -> io::Result<u64> { self.input.stream_position() }
    pub fn next(&mut self, check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Value>> {
        check()?; self.bytes.clear();
        let size = (&mut self.input).take(MAX_ROW_BYTES as u64 + 33).read_until(b'\n', &mut self.bytes)?;
        if size == 0 { return Ok(None); }
        if size > MAX_ROW_BYTES + 32 || self.bytes.last() != Some(&b'\n') { return Err(invalid()); }
        let value: Value = serde_json::from_slice(&self.bytes).map_err(io::Error::other)?;
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        if value["seq"].as_u64() != Some(self.sequence) { return Err(invalid()); }
        Ok(Some(value))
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
pub(crate) fn summarize(path: &Path, stream: crate::protocol::StreamId,
    mut original: crate::package::journal::StreamSummary, check: &dyn Fn() -> io::Result<()>) -> io::Result<crate::package::journal::StreamSummary> {
    use crate::package::{row::{RowCounts, RowKind}, outcome::GapRecord};
    let mut rows = Rows::open(path)?;
    let mut counts = RowCounts::default();
    let mut count = 0;
    let mut receipt = None;
    let mut gaps = 0;
    let mut dropped = 0_u64;
    while let Some(row) = rows.next(check)? {
        count += 1;
        receipt = Some(crate::protocol::SessionTimeUs(row["recv_t_us"].as_i64().ok_or_else(invalid)?));
        if let Some(kind) = row["kind"].as_str().map(RowKind::parse) {
            counts.count_row(&kind.tally(&row));
            if kind == RowKind::Gap {
                let gap: GapRecord = serde_json::from_value(row).map_err(io::Error::other)?;
                dropped = dropped.checked_add(gap.count.unwrap_or(0)).ok_or_else(invalid)?;
                gaps += 1; counts.count_gap(&gap);
            } else if kind == RowKind::health(stream) && row.get("health").is_some() { counts.count_health(); }
        }
    }
    if count != original.rows || receipt != original.last_receipt || gaps != original.gap_rows || dropped != original.dropped { return Err(invalid()); }
    counts.record_in(&mut original);
    check()?;
    Ok(original)
}
