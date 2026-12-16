//! Closed admission coverage for staging and final evidence comparison.
//! Fragmented periods are read from the ordered foreground evidence.
use crate::package::diagnostics::cause::technical_error;

use std::{fs, io, path::Path};
use crate::package::metadata::SelectedSourceKind;
use super::{domains::{Domain, Domains}, journal::{Provisional, SourceOrder, incremental::Store},
    raw::Raw, rows::PngReader, reconcile::ObservationKind, timeline::{Bounds, Eligibility, Span}};
use crate::protocol::SessionTimeUs;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosedCoverage { Ordered, Empty, Whole, Partial, Gap }

impl ClosedCoverage {
    fn observe(&mut self, partial: &mut Option<Span>, domain: Domain, can_store_span: bool, run: Span) {
        (*self, *partial) = match (*self, *partial) {
            (Self::Empty, _) if run == domain.span => (Self::Whole, None),
            (Self::Empty, _) if can_store_span => (Self::Partial, Some(run)),
            (Self::Partial, Some(prefix)) if prefix.start == domain.span.start && run.end == domain.span.end =>
                (Self::Gap, Span::new(prefix.end, run.start)),
            _ => (Self::Ordered, None),
        };
    }
}

pub(crate) struct History {
    domains: Domains,
    revision: u64,
    coverage: Vec<ClosedCoverage>,
    partial: Option<Span>,
    restaged: bool,
}
impl History {
    #[cfg(test)]
    pub(crate) fn revision(&self) -> u64 { self.revision }
    pub fn closed(domains: Domains, source: &SourceOrder, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        fs::create_dir_all(directory)?;
        let mut previous = 0;
        let mut coverage = Vec::new();
        let mut partial = None;
        for position in 0..domains.count() {
            check()?;
            let domain = domains.at(position)?;
            if domain.epoch <= previous { return Err(super::rows::invalid()); }
            previous = domain.epoch;
            let partial_available = partial.is_none();
            let (kind, span) = source.with_resolved(domain.epoch, &directory.join(format!("epoch-{}", domain.epoch)), check,
                |ordered| {
                    let mut kind = ClosedCoverage::Empty;
                    let mut partial = None;
                    ordered.emit_allowed_checked(domain.epoch, domain.span, |run| {
                        kind.observe(&mut partial, domain, partial_available, run);
                        Ok(())
                    }, check)?;
                    Ok((kind, partial))
                })?;
            if span.is_some() { partial = span; }
            coverage.push(kind);
        }
        check()?;
        Ok(Self { domains, revision: source.revision(), coverage, partial, restaged: false })
    }
    /// Compare every sealed run and classify changed coverage in the same pass.
    pub(crate) fn apply_sealed(&mut self, original: &SourceOrder, source: &SourceOrder, work: &Path,
        context: &Path, clock: &crate::package::metadata::AttemptClock, check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        if self.revision != original.revision() || self.revision > source.revision() || self.restaged { return Err(super::rows::invalid()); }
        let mut position = 0;
        let mut changed = false;
        let count = super::domains::visit_closed(context, clock, check, |domain| {
            if self.domains.at(position)? != domain { return Err(super::rows::invalid()); }
            position += 1;
            source.with_resolved(domain.epoch, work, check, |ordered| {
                let old_kind = self.coverage[(position - 1) as usize];
                let owns_span = matches!(old_kind, ClosedCoverage::Partial | ClosedCoverage::Gap);
                let can_store_span = self.partial.is_none() || owns_span;
                let mut kind = ClosedCoverage::Empty;
                let mut partial: Option<Span> = None;
                let mut observe = |run| kind.observe(&mut partial, domain, can_store_span, run);
                let same = if old_kind == ClosedCoverage::Ordered {
                    original.with_resolved(domain.epoch, &work.with_extension("original"), check, |prior| {
                        ordered.same_allowed(&prior, domain.epoch, domain.span, &mut observe, check)
                    })?
                } else {
                    let mut prior = self.inline_runs(domain)?.ok_or_else(super::rows::invalid)?.into_iter().flatten();
                    let mut same = true;
                    ordered.emit_allowed_checked(domain.epoch, domain.span, |run| {
                        observe(run);
                        same &= prior.next() == Some(run);
                        Ok(())
                    }, check)?;
                    same && prior.next().is_none()
                };
                if same { return Ok(()); }
                if self.revision == source.revision() { return Err(super::rows::invalid()); }
                if owns_span || partial.is_some() { self.partial = partial; }
                self.coverage[(position - 1) as usize] = kind;
                changed = true;
                Ok(())
            })
        })?;
        if self.domains.count() != count { return Err(super::rows::invalid()); }
        check()?;
        if changed {
            self.restaged = true;
            self.revision = source.revision();
        }
        Ok(changed)
    }
    pub fn domain(&self, epoch: u64, source: SelectedSourceKind) -> io::Result<Domain> {
        let domain = self.domains.find(epoch)?;
        if domain.source != source { return Err(technical_error(io::ErrorKind::Other, "Capture source disagrees with its admission")); }
        Ok(domain)
    }
    #[cfg(test)]
    pub fn same_decisions(&mut self, other: &mut Self, check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        check()?;
        if self.domains.count() != other.domains.count() { return Ok(false); }
        for position in 0..self.domains.count() {
            check()?;
            let domain = self.domains.at(position)?;
            if domain != other.domains.at(position)? { return Ok(false); }
            if self.inline_runs(domain)?.ok_or_else(super::rows::invalid)? !=
                other.inline_runs(domain)?.ok_or_else(super::rows::invalid)? {
                return Ok(false);
            }
        }
        check()?;
        Ok(true)
    }
    fn inline_runs(&self, domain: Domain) -> io::Result<Option<[Option<Span>; 2]>> {
        let kind = self.coverage.get(self.domains.position(domain.epoch)?).ok_or_else(super::rows::invalid)?;
        Ok(Some(match kind {
            ClosedCoverage::Empty => [None, None],
            ClosedCoverage::Whole => [Some(domain.span), None],
            ClosedCoverage::Partial => [Some(self.partial.ok_or_else(super::rows::invalid)?), None],
            ClosedCoverage::Gap => {
                let gap = self.partial.ok_or_else(super::rows::invalid)?;
                [Span::new(domain.span.start, gap.start), Span::new(gap.end, domain.span.end)]
            }
            ClosedCoverage::Ordered => return Ok(None),
        }))
    }
    pub(crate) fn inline_capture(&self, domain: Domain, bounds: Bounds) -> io::Result<Option<bool>> {
        let request = Permission::Capture(bounds);
        if !request.valid() { return Err(technical_error(io::ErrorKind::Other, "Invalid correction permission request")); }
        if !request.inside(domain.span) { return Ok(Some(false)); }
        let Some(inline) = self.inline_runs(domain)? else { return Ok(None); };
        Ok(Some(inline.into_iter().flatten().any(|run| request.inside(run))))
    }
    /// Select only complete allowed runs containing this physical segment's requests.
    pub(crate) fn permission_batch(&self, domain: Domain, requests: Vec<Permission>,
        check: &dyn Fn() -> io::Result<()>, ordered_batch: impl FnOnce(Vec<Permission>) -> io::Result<PermissionBatch>) -> io::Result<PermissionBatch> {
        let Some(inline) = self.inline_runs(domain)? else {
            return ordered_batch(requests);
        };
        for request in &requests {
            check()?;
            if !request.valid() { return Err(technical_error(io::ErrorKind::InvalidData, "Invalid correction permission request")); }
        }
        let mut runs = Vec::new();
        for run in inline.into_iter().flatten() {
            check()?;
            if requests.iter().any(|request| request.inside(run)) { runs.push(run); }
        }
        Ok(PermissionBatch { domain, runs })
    }
    #[cfg(test)]
    pub fn permits_capture(&mut self, epoch: u64, source: SelectedSourceKind, capture: Bounds,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        self.permits(epoch, source, Permission::Capture(capture), check)
    }
    #[cfg(test)]
    pub(crate) fn permits(&mut self, epoch: u64, source: SelectedSourceKind, request: Permission,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        check()?;
        let domain = self.domain(epoch, source)?;
        if !request.valid() { return Err(technical_error(io::ErrorKind::Other, "Invalid correction permission request")); }
        if !request.inside(domain.span) { return Ok(false); }
        Ok(self.inline_runs(domain)?.ok_or_else(super::rows::invalid)?.into_iter().flatten().any(|run| request.inside(run)))
    }

    /// Classify only the intersection with this history's finite admission.
    /// Input records may be uncertain; these runs are the resulting capture
    /// decisions used by permits_capture.
    #[cfg(test)]
    pub(crate) fn capture_decisions(&mut self, epoch: u64, source: SelectedSourceKind, window: Span,
        mut emit: impl FnMut(Span, bool) -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        check()?;
        let domain = self.domain(epoch, source)?;
        let Some(window) = domain.span.intersect(window) else { return Ok(()); };
        let mut cursor = window.start;
        for allowed in self.inline_runs(domain)?.ok_or_else(super::rows::invalid)?.into_iter().flatten().filter_map(|run| run.intersect(window)) {
            check()?;
            if let Some(gap) = Span::new(cursor, allowed.start) { emit(gap, false)?; }
            emit(allowed, true)?;
            cursor = allowed.end;
        }
        if let Some(gap) = Span::new(cursor, window.end) { check()?; emit(gap, false)?; }
        Ok(())
    }
}

/// The two existing authorization questions. Capture bounds are inclusive;
/// display is half-open and must be wholly covered by one finalized run.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Permission { Capture(Bounds), Display(Span) }
impl Permission {
    fn valid(self) -> bool {
        match self { Self::Capture(bounds) => bounds.earliest <= bounds.latest,
            Self::Display(span) => span.start < span.end }
    }
    fn start(self) -> crate::protocol::SessionTimeUs {
        match self { Self::Capture(bounds) => bounds.earliest, Self::Display(span) => span.start }
    }
    fn inside(self, run: Span) -> bool {
        match self {
            Self::Capture(bounds) => run.start <= bounds.earliest && bounds.latest < run.end,
            Self::Display(span) => run.start <= span.start && span.end <= run.end,
        }
    }
}

// A sufficient condition for each ordinary capture. Anything ambiguous
// goes through the same full reconciliation as the reference.
#[derive(Clone, Copy, Default)]
struct PngTail {
    uncertain_through: Option<SessionTimeUs>,
    banned_through: Option<SessionTimeUs>,
    allowed_from: Option<SessionTimeUs>,
}

impl PngTail {
    fn advance(&mut self, store: &mut Store, reader: &mut PngReader, prefix: &Provisional<Raw>, epoch: u64,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        let mut next = *self;
        store.advance_png(prefix, reader, &mut |read| {
            while let Some(change) = read()? {
                let item = change.observation;
                let e = item.evidence;
                if !e.scope.applies(epoch) || item.unchanged() { continue; }
                if e.eligibility != Eligibility::Allowed {
                    next.allowed_from = None;
                    next.uncertain_through = next.uncertain_through.max(Some(e.bounds.latest));
                    if matches!(item.observation, ObservationKind::Prohibition | ObservationKind::Boundary) {
                        next.banned_through = next.banned_through.max(Some(e.bounds.latest));
                    }
                } else if let Some(grant) = item.observed_grant()
                    && next.uncertain_through.is_none_or(|end| end < e.bounds.earliest)
                    && next.banned_through.is_none_or(|end| end < grant.earliest) {
                    next.allowed_from.get_or_insert(e.bounds.latest);
                }
            }
            Ok(())
        }, check)?;
        *self = next;
        Ok(())
    }
}

/// Owned by one live PNG writer. Never used for final authorization.
/// Keep one admission only. A newer admission needs all attempt-wide
/// prohibitions, so replay its first prefix before adopting later suffixes.
#[derive(Default)]
pub(crate) struct PngPrefix {
    current: Option<(u64, Store, PngTail)>,
    reader: PngReader,
}

/// Diagnostic partition of groups already sent to full ordering.
/// No additional evidence reads and no authority to decide a capture.
#[cfg(feature = "dev-log")]
#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct FallbackCounts {
    pub(crate) other_scope: u64,
    pub(crate) no_grant: u64,
    pub(crate) empty_span: u64,
    pub(crate) outside: u64,
    pub(crate) mixed: u64,
    pub(crate) covered_rows: u64,
    pub(crate) earlier_rows: u64,
    pub(crate) other_rows: u64,
}

impl PngPrefix {
    #[cfg(feature = "dev-log")]
    pub(crate) fn describe_fallback(&self, domain: Domain, remaining: &[Permission], covered: u64, counts: &mut FallbackCounts) {
        let Some((_, _, tail)) = self.current.as_ref().filter(|(epoch, _, _)|
            domain.source == SelectedSourceKind::Ordinary && domain.epoch != 0 && *epoch == domain.epoch)
        else { counts.other_scope += 1; return; };
        let Some(start) = tail.allowed_from else { counts.no_grant += 1; return; };
        let Some(run) = Span::new(start.max(domain.span.start), domain.span.end)
            else { counts.empty_span += 1; return; };
        counts.outside += 1;
        for &request in remaining {
            if request.start() < run.start { counts.earlier_rows += 1; }
            else { counts.other_rows += 1; }
        }
        counts.covered_rows += covered;
        counts.mixed += u64::from(covered > 0 && !remaining.is_empty());
    }

    #[cfg(any(test, feature = "dev-log"))]
    pub(crate) fn opens(&self) -> u64 { self.reader.opens() }

    /// Remove only proven captures from the seeds for ordered replay.
    /// The caller retains the original row order and checks each source.
    pub(crate) fn batch(&mut self, clock: crate::protocol::ClockOrigin, prefix: &Provisional<Raw>,
        domain: Domain, remaining: &mut Vec<Permission>, check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<Option<PermissionBatch>> {
        if domain.source != SelectedSourceKind::Ordinary || domain.epoch == 0 { return Ok(None); }
        if let Some((epoch, store, _)) = &self.current {
            if store.clock() != clock {
                return Err(technical_error(io::ErrorKind::InvalidData, "PNG evidence clock changed"));
            }
            if domain.epoch < *epoch { return Ok(None); }
        }
        if self.current.as_ref().is_none_or(|(epoch, _, _)| domain.epoch > *epoch) {
            let mut store = Store::live(clock);
            let mut tail = PngTail::default();
            tail.advance(&mut store, &mut self.reader, prefix, domain.epoch, check)?;
            self.current = Some((domain.epoch, store, tail));
        } else if let Some((epoch, store, tail)) = &mut self.current {
            tail.advance(store, &mut self.reader, prefix, *epoch, check)?;
        }
        let Some(start) = self.current.as_ref().and_then(|(_, _, tail)| tail.allowed_from)
            else { return Ok(None); };
        let Some(run) = Span::new(start.max(domain.span.start), domain.span.end) else { return Ok(None); };
        let total = remaining.len();
        remaining.retain(|r| !(matches!(r, Permission::Capture(_)) && r.valid() && r.inside(run)));
        if remaining.len() == total { return Ok(None); }
        Ok(Some(PermissionBatch { domain, runs: vec![run] }))
    }

    #[cfg(test)]
    pub(crate) fn normalized(&self) -> u64 {
        self.current.as_ref().map_or(0, |(_, store, _)| store.normalized())
    }
}

/// Only runs containing this bounded job's requests are retained. The complete
/// containing run, rather than the seed span, also checks transcoded timing and
/// joins without rereading history or collecting all runs in a time window.
pub(crate) struct PermissionBatch { domain: Domain, runs: Vec<Span> }
impl PermissionBatch {
    pub(crate) fn build(domain: Domain, ordered: Option<&super::journal::Ordered>, requests: Vec<Permission>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        Self::collect(domain, ordered, requests, true, check)
    }
    pub(crate) fn for_live_requests(domain: Domain, ordered: &super::journal::Ordered, requests: Vec<Permission>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        Self::collect(domain, Some(ordered), requests, false, check)
    }
    fn collect(domain: Domain, ordered: Option<&super::journal::Ordered>, mut requests: Vec<Permission>,
        read_to_end: bool, check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        if domain.epoch == 0 || domain.span.start > domain.span.end || requests.iter().any(|request| !request.valid()) {
            return Err(technical_error(io::ErrorKind::InvalidData, "Invalid correction permission batch"));
        }
        if domain.span.start == domain.span.end {
            return Ok(Self { domain, runs: Vec::new() });
        }
        let mut runs = Vec::new();
        let ordered = ordered.ok_or_else(|| technical_error(io::ErrorKind::InvalidData, "Missing correction evidence"))?;
        requests.sort_unstable_by_key(|request| request.start());
        let mut seeds = requests.into_iter().peekable();
        ordered.with_run_cursor(domain.epoch, domain.span, check, |next| {
            while read_to_end || seeds.peek().is_some() {
                let Some(run) = next()? else { break; };
                check()?;
                if Self::consume_run(&mut seeds, run) { runs.push(run); }
            }
            Ok(())
        })?;
        check()?;
        Ok(Self { domain, runs })
    }
    fn consume_run(seeds: &mut std::iter::Peekable<impl Iterator<Item = Permission>>, run: Span) -> bool {
        let mut needed = false;
        while seeds.peek().is_some_and(|request| request.start() < run.end) {
            needed |= seeds.next().expect("peeked request").inside(run);
        }
        needed
    }
    /// Callers seed each original capture/display needed by the current job.
    /// A rewritten picture may use any span inside that same finalized run.
    pub(crate) fn permits(&self, epoch: u64, source: SelectedSourceKind, request: Permission) -> io::Result<bool> {
        if self.domain.epoch != epoch || self.domain.source != source {
            return Err(technical_error(io::ErrorKind::InvalidData, "Correction request disagrees with its admission"));
        }
        if !request.valid() { return Err(technical_error(io::ErrorKind::InvalidData, "Invalid correction permission request")); }
        if !request.inside(self.domain.span) { return Ok(false); }
        let index = self.runs.partition_point(|run| run.start <= request.start());
        Ok(index != 0 && request.inside(self.runs[index - 1]))
    }
    #[cfg(test)]
    pub(super) fn retained_runs(&self) -> usize { self.runs.len() }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureRequest { pub epoch: u64, pub source: SelectedSourceKind, pub bounds: Bounds }
