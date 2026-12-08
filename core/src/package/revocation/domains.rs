//! Exact closed admissions from reserved lifecycle rows, not diagnostic traces.
//! One active epoch and one pending discontinuity suffice for arbitrary history.
use crate::package::diagnostics::cause::technical_error;

use std::{fs::File, io::{self, BufRead, BufReader, Read}, path::Path};
use serde::{Deserialize, Serialize};
use crate::{package::{journal::MAX_ROW_BYTES, metadata::{AttemptClock, SelectedSourceKind}}, protocol::SessionTimeUs};
use super::timeline::Span;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Domain { pub epoch: u64, pub span: Span, pub source: SelectedSourceKind }
#[derive(Deserialize)]
struct Row {
    kind: Option<String>, command: Option<String>, admission_epoch: Option<u64>, recv_t_us: SessionTimeUs,
    cutoff_t_us: Option<SessionTimeUs>, paused_start_t_us: Option<SessionTimeUs>,
    start_t_us: Option<SessionTimeUs>, end_t_us: Option<SessionTimeUs>, previous_admission_epoch: Option<u64>,
    capture_source: Option<SelectedSourceKind>,
}

pub(crate) enum Domains { Single(Domain), Closed(Vec<Domain>) }
impl Domains {
    pub fn build(context: &Path, clock: &AttemptClock, check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        let mut domains = Vec::new();
        visit_closed(context, clock, check, |domain| {
            domains.push(domain);
            Ok(())
        })?;
        Ok(Self::Closed(domains))
    }
    fn entries(&self) -> &[Domain] {
        match self { Self::Single(domain) => std::slice::from_ref(domain), Self::Closed(domains) => domains }
    }
    pub fn count(&self) -> u64 { self.entries().len() as u64 }
    pub fn at(&self, index: u64) -> io::Result<Domain> {
        let index = usize::try_from(index).map_err(|_| invalid())?;
        self.entries().get(index).copied().ok_or_else(invalid)
    }
    pub fn position(&self, epoch: u64) -> io::Result<usize> {
        self.entries().binary_search_by_key(&epoch, |domain| domain.epoch).map_err(|_| invalid())
    }
    pub fn find(&self, epoch: u64) -> io::Result<Domain> {
        Ok(self.entries()[self.position(epoch)?])
    }
}
/// The existing lifecycle parser streamed directly from the required context
/// journal. Output stays provisional until this entire validation succeeds.
pub(crate) fn visit_closed(context: &Path, clock: &AttemptClock, check: &dyn Fn() -> io::Result<()>,
    mut emit: impl FnMut(Domain) -> io::Result<()>) -> io::Result<u64> {
    check()?;
    let first = clock.utc_anchors.first().ok_or_else(invalid)?.admission_epoch.0;
    let final_boundary = clock.last_admitted_boundary.ok_or_else(invalid)?;
    let stop = clock.stop.ok_or_else(invalid)?;
    if first == 0 || final_boundary.time > stop.time { return Err(invalid()); }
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
                    emit(domain)?; count = count.checked_add(1).ok_or_else(invalid)?;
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
                        emit(domain)?; count = count.checked_add(1).ok_or_else(invalid)?;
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
    Ok(count)
}

fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "The closed admission history is incomplete or inconsistent") }

fn closed_span(start: SessionTimeUs, end: SessionTimeUs) -> io::Result<Span> {
    if start > end { return Err(invalid()); }
    Ok(Span { start, end })
}

