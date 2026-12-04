//! Fixed-size disk index of final allowed runs. Binary search avoids retaining
//! an attempt-sized interval vector or rereading the whole history per frame.
use std::{fs::File, io::{self, Read, Seek, SeekFrom, Write}, path::Path};
use crate::protocol::SessionTimeUs;
use super::timeline::{Bounds, Span};

const MAGIC: &[u8; 8] = b"SFALLOW1";
const HEADER: u64 = 32;
const RECORD: u64 = 16;

pub(super) struct Builder {
    file: File,
    revision: u64,
    admission: u64,
    count: u64,
    last_end: Option<SessionTimeUs>,
}
impl Builder {
    pub fn create(path: &Path, revision: u64, admission: u64) -> io::Result<Self> {
        if admission == 0 { return Err(invalid()); }
        let mut file = File::options().read(true).write(true).create_new(true).open(path)?;
        // A placeholder is not a valid sealed index, including for zero runs.
        file.write_all(&[0; HEADER as usize])?;
        Ok(Self { file, revision, admission, count: 0, last_end: None })
    }
    pub fn push(&mut self, span: Span) -> io::Result<()> {
        if span.start >= span.end || self.last_end.is_some_and(|end| end >= span.start) { return Err(invalid()); }
        self.file.write_all(&span.start.0.to_le_bytes())?;
        self.file.write_all(&span.end.0.to_le_bytes())?;
        self.count = self.count.checked_add(1).ok_or_else(invalid)?;
        self.last_end = Some(span.end);
        Ok(())
    }
    pub fn finish(mut self) -> io::Result<Index> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(MAGIC)?;
        for value in [self.revision, self.admission, self.count] { self.file.write_all(&value.to_le_bytes())?; }
        self.file.sync_all()?;
        Ok(Index { file: self.file, admission: self.admission, count: self.count })
    }
}

pub(crate) struct Index { file: File, admission: u64, count: u64 }
impl Index {
    #[cfg(test)]
    pub fn open(path: &Path, revision: u64, admission: u64) -> io::Result<Self> {
        Self::open_checked(path, revision, admission, &|| Ok(()))
    }
    pub fn open_checked(path: &Path, revision: u64, admission: u64, check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        let mut file = File::open(path)?;
        let mut header = [0; HEADER as usize]; file.read_exact(&mut header)?;
        let number = |start| u64::from_le_bytes(header[start..start + 8].try_into().unwrap());
        let count = number(24);
        if &header[..8] != MAGIC || number(8) != revision || number(16) != admission || admission == 0
            || count.checked_mul(RECORD).and_then(|bytes| bytes.checked_add(HEADER)) != Some(file.metadata()?.len()) {
            return Err(invalid());
        }
        let mut result = Self { file, admission, count };
        let mut last_end = None;
        for index in 0..count {
            check()?;
            let span = result.read(index)?;
            if last_end.is_some_and(|end| end >= span.start) { return Err(invalid()); }
            last_end = Some(span.end);
        }
        check()?;
        Ok(result)
    }
    pub fn admission(&self) -> u64 { self.admission }
    /// Compare validated decisions, not the revision identifying their evidence.
    pub(super) fn same_runs(&mut self, other: &mut Self, check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        check()?;
        if self.admission != other.admission || self.count != other.count { return Ok(false); }
        for position in 0..self.count {
            check()?;
            if self.read(position)? != other.read(position)? { return Ok(false); }
        }
        check()?;
        Ok(true)
    }
    fn read(&mut self, index: u64) -> io::Result<Span> {
        if index >= self.count { return Err(invalid()); }
        let offset = index.checked_mul(RECORD).and_then(|bytes| bytes.checked_add(HEADER)).ok_or_else(invalid)?;
        self.file.seek(SeekFrom::Start(offset))?;
        let mut bytes = [0; RECORD as usize]; self.file.read_exact(&mut bytes)?;
        Span::new(SessionTimeUs(i64::from_le_bytes(bytes[..8].try_into().unwrap())),
            SessionTimeUs(i64::from_le_bytes(bytes[8..].try_into().unwrap()))).ok_or_else(invalid)
    }
    /// First run whose exclusive end is greater than the requested point.
    fn lower(&mut self, at: SessionTimeUs) -> io::Result<u64> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let middle = lo + (hi - lo) / 2;
            if self.read(middle)?.end <= at { lo = middle + 1; } else { hi = middle; }
        }
        Ok(lo)
    }
    /// Every possible capture instant must be inside one allowed run. The
    /// upper capture bound is inclusive; a run's display end is exclusive.
    pub fn permits_capture(&mut self, capture: Bounds) -> io::Result<bool> {
        if capture.earliest > capture.latest { return Err(invalid()); }
        let index = self.lower(capture.earliest)?;
        if index == self.count { return Ok(false); }
        let run = self.read(index)?;
        Ok(run.start <= capture.earliest && capture.latest < run.end)
    }
    pub fn fragments(&mut self, display: Span, mut emit: impl FnMut(Span) -> io::Result<()>) -> io::Result<()> {
        if display.start >= display.end { return Err(invalid()); }
        let mut index = self.lower(display.start)?;
        while index < self.count {
            let run = self.read(index)?;
            if run.start >= display.end { break; }
            if let Some(fragment) = display.intersect(run) { emit(fragment)?; }
            index += 1;
        }
        Ok(())
    }
}
fn invalid() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "Invalid sealed foreground interval index") }
