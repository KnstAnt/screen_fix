//! Bounded consumer of the closed lifecycle and foreground indices. The same
//! query path is used by staging and by the final accepted-revision rescan.
use std::{fs, io, path::{Path, PathBuf}};
use crate::package::metadata::SelectedSourceKind;
use super::{domains::{Domain, Domains}, index::Index, journal::SourceOrder, timeline::{Bounds, Span}};

pub(crate) struct History {
    domains: Domains,
    directory: PathBuf,
    revision: u64,
    cached: Option<Index>,
}
impl History {
    pub fn build(mut domains: Domains, source: SourceOrder, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        fs::create_dir_all(directory)?;
        for position in 0..domains.count() {
            check()?;
            let domain = domains.at(position)?;
            if domain.source == SelectedSourceKind::Elevated { continue; }
            let scratch = directory.join(format!("epoch-{}", domain.epoch));
            let ordered = source.resolve_checked(domain.epoch, &scratch, check)?;
            let index = ordered.build_index_checked(domain.epoch, domain.span,
                &directory.join(format!("{}.idx", domain.epoch)), check)?;
            drop(index); drop(ordered);
            check()?; fs::remove_dir_all(scratch)?;
        }
        check()?;
        Ok(Self { domains, directory: directory.to_owned(), revision: source.revision(), cached: None })
    }
    pub fn domain(&mut self, epoch: u64, source: SelectedSourceKind) -> io::Result<Domain> {
        let domain = self.domains.find(epoch)?;
        if domain.source != source { return Err(io::Error::other("Capture source disagrees with its admission")); }
        Ok(domain)
    }
    /// Exact equivalence over the frozen capture domains. A newer accepted
    /// event can leave every media decision unchanged (including after Stop).
    /// Each index is validated against its own evidence revision before its
    /// canonical runs are compared. IO/cancellation never means equality.
    pub fn same_decisions(&mut self, other: &mut Self, check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        check()?;
        if self.domains.count() != other.domains.count() { return Ok(false); }
        for position in 0..self.domains.count() {
            check()?;
            let domain = self.domains.at(position)?;
            if domain != other.domains.at(position)? { return Ok(false); }
            if domain.source != SelectedSourceKind::Elevated
                && !self.index(domain.epoch, check)?.same_runs(other.index(domain.epoch, check)?, check)? {
                return Ok(false);
            }
        }
        check()?;
        Ok(true)
    }
    fn index(&mut self, epoch: u64, check: &dyn Fn() -> io::Result<()>) -> io::Result<&mut Index> {
        check()?;
        if self.cached.as_ref().is_none_or(|index| index.admission() != epoch) {
            self.cached = Some(Index::open_checked(&self.directory.join(format!("{epoch}.idx")), self.revision, epoch, check)?);
        }
        self.cached.as_mut().ok_or_else(|| io::Error::other("Missing admission index"))
    }
    pub fn permits_capture(&mut self, epoch: u64, source: SelectedSourceKind, capture: Bounds,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
        check()?;
        let domain = self.domain(epoch, source)?;
        if capture.earliest > capture.latest { return Err(io::Error::other("Invalid capture uncertainty")); }
        if capture.earliest < domain.span.start || capture.latest >= domain.span.end { return Ok(false); }
        if source == SelectedSourceKind::Elevated { return Ok(true); }
        self.index(epoch, check)?.permits_capture(capture)
    }
    pub fn fragments(&mut self, epoch: u64, source: SelectedSourceKind, display: Span,
        mut emit: impl FnMut(Span) -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        check()?;
        let domain = self.domain(epoch, source)?;
        let Some(display) = domain.span.intersect(display) else { return Ok(()); };
        if source == SelectedSourceKind::Elevated { return emit(display); }
        self.index(epoch, check)?.fragments(display, |span| { check()?; emit(span) })
    }
}
