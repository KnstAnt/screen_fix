//! Exact closed admissions from reserved lifecycle rows, not diagnostic traces.
//! One active epoch and one pending discontinuity suffice for arbitrary history.
use crate::package::diagnostics::cause::technical_error;

use std::{fs::{self, File}, io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write}, path::Path};
use serde::{Deserialize, Serialize};
use crate::{package::{journal::MAX_ROW_BYTES, metadata::{AttemptClock, SelectedSourceKind}}, protocol::SessionTimeUs};
use super::timeline::Span;

const HEADER: u64 = 16;
const RECORD: u64 = 32;
const MAGIC: &[u8; 8] = b"SF EPOCH";
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Domain { pub epoch: u64, pub span: Span, pub source: SelectedSourceKind }
#[derive(Deserialize)]
struct Row {
    kind: Option<String>, command: Option<String>, admission_epoch: Option<u64>, recv_t_us: SessionTimeUs,
    cutoff_t_us: Option<SessionTimeUs>, paused_start_t_us: Option<SessionTimeUs>,
    start_t_us: Option<SessionTimeUs>, end_t_us: Option<SessionTimeUs>, previous_admission_epoch: Option<u64>,
    capture_source: Option<SelectedSourceKind>,
}

pub(crate) struct Domains { file: File, count: u64 }
impl Domains {
    pub fn build(context: &Path, clock: &AttemptClock, path: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        let first = clock.utc_anchors.first().ok_or_else(invalid)?.admission_epoch.0;
        let final_boundary = clock.last_admitted_boundary.ok_or_else(invalid)?;
        let stop = clock.stop.ok_or_else(invalid)?;
        if first == 0 || final_boundary.time > stop.time { return Err(invalid()); }
        let mut file = File::create_new(path)?;
        let result = (|| {
            file.write_all(&[0; HEADER as usize])?;
            let mut reader = BufReader::new(File::open(context)?);
            let mut active = Some((first, SessionTimeUs(0), None));
            let mut closed: Option<Domain> = None;
            let mut reopening = None;
            let mut stopped = false;
            let mut count = 0_u64;
            let mut bytes = Vec::new();
            loop {
                check()?;
                bytes.clear();
                let size = (&mut reader).take(MAX_ROW_BYTES as u64 + 1).read_until(b'\n', &mut bytes)?;
                if size == 0 { break; }
                if size > MAX_ROW_BYTES || bytes.last() != Some(&b'\n') { return Err(invalid()); }
                let row: Row = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                match row.kind.as_deref() {
                    Some("pause") => {
                        if stopped || reopening.is_some() { return Err(invalid()); }
                        let (epoch, start, expected_source) = active.take().ok_or_else(invalid)?;
                        let end = row.cutoff_t_us.ok_or_else(invalid)?;
                        let source = row.capture_source.ok_or_else(invalid)?;
                        if row.admission_epoch != Some(epoch) || expected_source.is_some_and(|expected| expected != source) {
                            return Err(invalid());
                        }
                        let domain = Domain { epoch, span: closed_span(start, end)?, source };
                        if domain.span.start < domain.span.end {
                            append(&mut file, domain)?; count = count.checked_add(1).ok_or_else(invalid)?;
                        }
                        closed = Some(domain);
                    }
                    Some("discontinuity") => {
                        let previous = closed.ok_or_else(invalid)?;
                        let epoch = row.admission_epoch.ok_or_else(invalid)?;
                        let end = row.end_t_us.ok_or_else(invalid)?;
                        if stopped || active.is_some() || reopening.is_some() || epoch <= previous.epoch
                            || row.previous_admission_epoch != Some(previous.epoch)
                            || row.start_t_us != Some(previous.span.end) || end < previous.span.end { return Err(invalid()); }
                        reopening = Some((epoch, end));
                    }
                    Some("resume") => {
                        let (epoch, start) = reopening.take().ok_or_else(invalid)?;
                        if stopped || active.is_some() || row.admission_epoch != Some(epoch) || row.recv_t_us != start
                            || row.paused_start_t_us != closed.map(|domain| domain.span.end) { return Err(invalid()); }
                        active = Some((epoch, start, Some(row.capture_source.ok_or_else(invalid)?)));
                    }
                    Some("recorder_control") if row.command.as_deref() == Some("stop_boundary") => {
                        if stopped || reopening.is_some() { return Err(invalid()); }
                        let source = row.capture_source.ok_or_else(invalid)?;
                        let end = row.cutoff_t_us.ok_or_else(invalid)?;
                        if row.admission_epoch != Some(final_boundary.epoch.0) || end != final_boundary.time { return Err(invalid()); }
                        if let Some((epoch, start, expected_source)) = active.take() {
                            if epoch != final_boundary.epoch.0 || expected_source.is_some_and(|expected| expected != source) {
                                return Err(invalid());
                            }
                            let domain = Domain { epoch, span: closed_span(start, end)?, source };
                            if domain.span.start < domain.span.end {
                            append(&mut file, domain)?; count = count.checked_add(1).ok_or_else(invalid)?;
                        }
                            closed = Some(domain);
                        }
                        let last = closed.ok_or_else(invalid)?;
                        if last.epoch != final_boundary.epoch.0 || last.span.end != end || last.source != source { return Err(invalid()); }
                        stopped = true;
                    }
                    _ => {}
                }
            }
            if !stopped || active.is_some() || reopening.is_some() { return Err(invalid()); }
            check()?;
            file.seek(SeekFrom::Start(0))?; file.write_all(MAGIC)?; file.write_all(&count.to_le_bytes())?;
            file.sync_all()?; check()?;
            Ok(count)
        })();
        drop(file);
        match result {
            Ok(count) => Ok(Self { file: File::open(path)?, count }),
            Err(error) => { let _ = fs::remove_file(path); Err(error) }
        }
    }
    pub fn count(&self) -> u64 { self.count }
    pub fn at(&mut self, index: u64) -> io::Result<Domain> {
        if index >= self.count { return Err(invalid()); }
        self.file.seek(SeekFrom::Start(index.checked_mul(RECORD).and_then(|offset| offset.checked_add(HEADER)).ok_or_else(invalid)?))?;
        let mut bytes = [0; RECORD as usize]; self.file.read_exact(&mut bytes)?;
        let number = |start| u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap());
        Ok(Domain { epoch: number(0), span: Span::new(SessionTimeUs(number(8) as i64), SessionTimeUs(number(16) as i64)).ok_or_else(invalid)?,
            source: match number(24) { 0 => SelectedSourceKind::Ordinary, 1 => SelectedSourceKind::Elevated, _ => return Err(invalid()) } })
    }
    pub fn find(&mut self, epoch: u64) -> io::Result<Domain> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi { let mid = lo + (hi - lo) / 2; if self.at(mid)?.epoch < epoch { lo = mid + 1; } else { hi = mid; } }
        let domain = self.at(lo)?;
        if domain.epoch != epoch { return Err(invalid()); }
        Ok(domain)
    }
}
fn append(file: &mut File, domain: Domain) -> io::Result<()> {
    for number in [domain.epoch, domain.span.start.0 as u64, domain.span.end.0 as u64,
        match domain.source { SelectedSourceKind::Ordinary => 0, SelectedSourceKind::Elevated => 1 }] {
        file.write_all(&number.to_le_bytes())?;
    }
    Ok(())
}
fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "The closed admission history is incomplete or inconsistent") }

fn closed_span(start: SessionTimeUs, end: SessionTimeUs) -> io::Result<Span> {
    if start > end { return Err(invalid()); }
    Ok(Span { start, end })
}

/// The same fixed-record domain format, edited only in a private root-T stage.
/// Empty live epochs remain searchable boundaries; closed package build keeps
/// its existing nonempty-domain contract.
pub(crate) struct LiveEditor { file: File, count: u64 }
impl LiveEditor {
    pub(crate) fn create(previous: Option<&Path>, destination: &Path) -> io::Result<Self> {
        if let Some(previous) = previous {
            if destination.try_exists()? { return Err(invalid()); }
            fs::copy(previous, destination)?;
            let mut file = File::options().read(true).write(true).open(destination)?;
            let count = live_header(&mut file)?;
            Ok(Self { file, count })
        } else {
            let mut file = File::options().read(true).write(true).create_new(true).open(destination)?;
            file.write_all(MAGIC)?; file.write_all(&0_u64.to_le_bytes())?;
            Ok(Self { file, count: 0 })
        }
    }
    pub(crate) fn set(&mut self, domain: Domain) -> io::Result<()> {
        if domain.epoch == 0 || domain.span.start > domain.span.end { return Err(invalid()); }
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi { let mid = lo + (hi-lo)/2; if live_at(&mut self.file, self.count, mid)?.epoch < domain.epoch { lo = mid + 1; } else { hi = mid; } }
        if lo < self.count {
            let old = live_at(&mut self.file, self.count, lo)?;
            if old.epoch != domain.epoch || old.span.start != domain.span.start || old.source != domain.source
                || (old.span.end != SessionTimeUs(i64::MAX) && old.span.end != domain.span.end) { return Err(invalid()); }
        } else if lo != self.count { return Err(invalid()); }
        if lo != 0 {
            let previous = live_at(&mut self.file, self.count, lo - 1)?;
            if previous.epoch >= domain.epoch || previous.span.end > domain.span.start { return Err(invalid()); }
        }
        if lo + 1 < self.count {
            let next = live_at(&mut self.file, self.count, lo + 1)?;
            if domain.epoch >= next.epoch || domain.span.end > next.span.start { return Err(invalid()); }
        }
        let count = if lo == self.count { self.count.checked_add(1).ok_or_else(invalid)? } else { self.count };
        self.file.seek(SeekFrom::Start(HEADER.checked_add(lo.checked_mul(RECORD).ok_or_else(invalid)?).ok_or_else(invalid)?))?;
        append(&mut self.file, domain)?; self.count = count;
        Ok(())
    }
    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(8))?; self.file.write_all(&self.count.to_le_bytes())?; self.file.sync_all()
    }
}
fn live_header(file: &mut File) -> io::Result<u64> {
    file.seek(SeekFrom::Start(0))?; let mut bytes = [0; HEADER as usize]; file.read_exact(&mut bytes)?;
    let count = u64::from_le_bytes(bytes[8..].try_into().unwrap());
    if &bytes[..8] != MAGIC || count.checked_mul(RECORD).and_then(|n| n.checked_add(HEADER)) != Some(file.metadata()?.len()) { return Err(invalid()); }
    Ok(count)
}
fn live_at(file: &mut File, count: u64, position: u64) -> io::Result<Domain> {
    if position >= count { return Err(invalid()); }
    file.seek(SeekFrom::Start(HEADER.checked_add(position.checked_mul(RECORD).ok_or_else(invalid)?).ok_or_else(invalid)?))?;
    let mut bytes = [0; RECORD as usize]; file.read_exact(&mut bytes)?;
    let number = |n| u64::from_le_bytes(bytes[n..n+8].try_into().unwrap());
    let domain = Domain { epoch: number(0), span: Span { start: SessionTimeUs(number(8) as i64), end: SessionTimeUs(number(16) as i64) },
        source: match number(24) { 0 => SelectedSourceKind::Ordinary, 1 => SelectedSourceKind::Elevated, _ => return Err(invalid()) } };
    if domain.epoch == 0 || domain.span.start > domain.span.end { return Err(invalid()); }
    Ok(domain)
}
pub(crate) fn live_affected(path: &Path, from: SessionTimeUs, check: &dyn Fn() -> io::Result<()>,
    mut accept: impl FnMut(Domain) -> io::Result<()>) -> io::Result<()> {
    let mut file = File::open(path)?; let count = live_header(&mut file)?;
    let (mut lo, mut hi) = (0, count);
    while lo < hi { check()?; let mid = lo + (hi-lo)/2; if live_at(&mut file, count, mid)?.span.end <= from { lo = mid + 1; } else { hi = mid; } }
    for position in lo..count {
        check()?; let domain = live_at(&mut file, count, position)?;
        if domain.span.start < domain.span.end && domain.source == SelectedSourceKind::Ordinary { accept(domain)?; }
    }
    Ok(())
}

pub(crate) fn live_find(path: &Path, epoch: u64) -> io::Result<Option<Domain>> {
    let mut file = File::open(path)?; let count = live_header(&mut file)?;
    let (mut lo, mut hi) = (0, count);
    while lo < hi { let mid = lo + (hi-lo)/2; if live_at(&mut file, count, mid)?.epoch < epoch { lo = mid + 1; } else { hi = mid; } }
    if lo == count { return Ok(None); }
    let domain = live_at(&mut file, count, lo)?;
    Ok((domain.epoch == epoch).then_some(domain))
}
