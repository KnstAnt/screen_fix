//! Exact closed admissions from reserved lifecycle rows, not diagnostic traces.
//! One active epoch and one pending discontinuity suffice for arbitrary history.
use std::{fs::{self, File}, io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write}, path::Path};
use serde::Deserialize;
use crate::{package::{journal::MAX_ROW_BYTES, metadata::{AttemptClock, SelectedSourceKind}}, protocol::SessionTimeUs};
use super::timeline::Span;

const HEADER: u64 = 16;
const RECORD: u64 = 32;
const MAGIC: &[u8; 8] = b"SF EPOCH";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    /// One actual admission clipped to a finite, acknowledged live snapshot.
    /// Callers must defer artifacts outside the fence rather than withdrawing
    /// them merely because the snapshot does not yet include their time range.
    pub fn snapshot(domain: Domain, path: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        if domain.epoch == 0 || domain.span.start >= domain.span.end { return Err(invalid()); }
        let mut file = File::create_new(path)?;
        file.write_all(MAGIC)?;
        file.write_all(&1_u64.to_le_bytes())?;
        append(&mut file, domain)?;
        file.sync_all()?;
        drop(file);
        check()?;
        Ok(Self { file: File::open(path)?, count: 1 })
    }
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
fn invalid() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "The closed admission history is incomplete or inconsistent") }

fn closed_span(start: SessionTimeUs, end: SessionTimeUs) -> io::Result<Span> {
    if start > end { return Err(invalid()); }
    Ok(Span { start, end })
}
