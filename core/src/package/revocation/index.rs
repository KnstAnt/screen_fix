//! Fixed-size disk index of final allowed runs. Binary search avoids retaining
//! an attempt-sized interval vector or rereading the whole history per frame.
use crate::package::diagnostics::cause::technical_error;

use std::{fs::{self, File}, io::{self, Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}, sync::{Arc, atomic::{AtomicBool, Ordering}}};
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
        Ok(Index { file: self.file, revision: self.revision, admission: self.admission, count: self.count })
    }
}

pub(crate) struct Index { file: File, revision: u64, admission: u64, count: u64 }
/// Immutable validated artifact. A disk epoch head can own its files without a
/// resident descriptor; bounded live views pin retired heads until release.
pub(crate) struct Validated {
    path: PathBuf, lease: Arc<ArtifactLease>, revision: u64, admission: u64, count: u64,
}
/// A query pins the directory under the short cache lock BEFORE opening or
/// validating an evicted artifact outside it. This lease promises no permission.
pub(crate) struct ArtifactLease { directory: PathBuf, retired: AtomicBool, deferred: Option<Arc<AtomicBool>> }
impl ArtifactLease {
    pub(crate) fn new_deferred(directory: &Path, deferred: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self { directory: directory.to_owned(), retired: AtomicBool::new(false), deferred: Some(deferred) })
    }
    pub(crate) fn directory(&self) -> &Path { &self.directory }
    pub(crate) fn retire(&self) { self.retired.store(true, Ordering::Release); }
}
impl Validated {
    pub(crate) fn path(&self) -> &Path { &self.path }
    pub(crate) fn directory(&self) -> &Path { self.lease.directory() }
    pub(crate) fn revision(&self) -> u64 { self.revision }
    pub(crate) fn lease(&self) -> Arc<ArtifactLease> { self.lease.clone() }
    pub(crate) fn reopen_with_lease(path: &Path, revision: u64, admission: u64, lease: Arc<ArtifactLease>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Arc<Self>> {
        Ok(Index::open_checked(path, revision, admission, check)?.validated_with_lease(path, lease))
    }
    pub(crate) fn reader(&self, check: &dyn Fn() -> io::Result<()>) -> io::Result<Index> {
        check()?;
        let mut file = File::open(&self.path)?;
        let mut header = [0; HEADER as usize]; file.read_exact(&mut header)?;
        let number = |start| u64::from_le_bytes(header[start..start+8].try_into().unwrap());
        if &header[..8] != MAGIC || number(8) != self.revision || number(16) != self.admission
            || number(24) != self.count || self.count.checked_mul(RECORD).and_then(|n| n.checked_add(HEADER)) != Some(file.metadata()?.len()) { return Err(invalid()); }
        // Validation belongs to this immutable descriptor. Each consumer owns
        // a fresh file cursor; neither a shared seek mutex nor try_clone is used.
        Ok(Index { file, revision: self.revision, admission: self.admission, count: self.count })
    }
}
impl Drop for ArtifactLease {
    fn drop(&mut self) {
        if self.retired.load(Ordering::Acquire) && self.deferred.as_ref().is_none_or(|deferred| !deferred.load(Ordering::Acquire)) {
            let _ = fs::remove_dir_all(&self.directory);
        }
        // Final owned workspace cleanup still checks/propagates any remnant.
    }
}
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
        let mut result = Self { file, revision, admission, count };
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
    pub(crate) fn validated_with_lease(self, path: &Path, lease: Arc<ArtifactLease>) -> Arc<Validated> {
        Arc::new(Validated { path: path.to_owned(), lease, revision: self.revision,
            admission: self.admission, count: self.count })
    }
    pub(super) fn same_within(&mut self, other: &mut Self, span: Span, check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        if self.admission != other.admission { return Ok(false); }
        let (mut left, mut right) = (self.lower(span.start)?, other.lower(span.start)?);
        loop {
            check()?;
            let a = self.next_within(span, &mut left)?;
            let b = other.next_within(span, &mut right)?;
            if a != b { return Ok(false); }
            if a.is_none() { return Ok(true); }
        }
    }
    fn next_within(&mut self, span: Span, position: &mut u64) -> io::Result<Option<Span>> {
        if *position == self.count { return Ok(None); }
        let run = self.read(*position)?; *position = (*position).checked_add(1).ok_or_else(invalid)?;
        Ok(run.intersect(span))
    }
    /// Compare validated decisions, not the revision identifying their evidence.
    #[cfg(test)]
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
fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "Invalid sealed foreground interval index") }
