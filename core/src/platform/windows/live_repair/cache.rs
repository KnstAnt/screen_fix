//! Serial adoption of the native evidence prefix by the existing correction owners.
use super::*;
use crate::package::revocation::{journal::incremental::{self, Store}, timeline::{Bounds, Scope}};

#[derive(Default)]
pub(super) struct History { builder: Option<Builder> }
struct Builder { store: Store, grant_bounds: Option<Bounds>, counts: Counts }

impl History {
    pub(super) fn advance(&mut self, snapshot: &Snapshot, epochs: &Epochs) -> io::Result<Option<Changes>> {
        snapshot.check()?;
        let builder = self.builder.get_or_insert_with(|| Builder { store: Store::live(snapshot.clock),
            grant_bounds: None, counts: Counts::default() });
        if builder.store.clock() != snapshot.clock { return Err(invalid()); }
        if builder.store.revision() == snapshot.prefix.revision() { return Ok(None); }
        let mut changes = None;
        builder.ingest(epochs, &snapshot.prefix, &|| snapshot.check(), &mut changes)?;
        Ok(changes)
    }

    #[cfg(test)]
    pub(super) fn normalized(&self) -> u64 { self.builder.as_ref().unwrap().store.normalized() }

    #[cfg(feature = "dev-log")]
    pub(super) fn report_operations(&self, registrations: u64) {
        if let Some(builder) = &self.builder {
            crate::devlog::devlog!("approval_repair", "action=history_operations normalized={} registrations={registrations} grant_impact_rows={} global_loss={} global_unknown={}",
                builder.store.normalized(), builder.counts.grant_impact_rows, builder.counts.global_loss, builder.counts.global_unknown);
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Changes {
    scoped: Option<incremental::ScopedChanges>,
    registrations: Option<(u64, u64)>,
    attempt: Option<(SessionTimeUs, u64)>,
}
impl Changes {
    pub(super) fn registration(revision: u64) -> Self {
        Self { registrations: Some((revision, revision)), ..Default::default() }
    }

    pub(super) fn include(target: &mut Option<Self>, next: Self) {
        *target = Some(target.map_or(next, |old| old.merge(next)));
    }
    fn merge(self, next: Self) -> Self {
        let join = |left: Option<(u64, u64)>, right| match (left, right) {
            (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
            (range, None) | (None, range) => range,
        };
        let registrations = join(self.registrations, next.registrations);
        let scoped = match (self.scoped, next.scoped) {
            (Some(a), Some(b)) => Some(a.merge(b)),
            (value, None) | (None, value) => value,
        };
        let attempt = match (self.attempt, next.attempt) {
            (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
            (range, None) | (None, range) => range,
        };
        Self { scoped, registrations, attempt }
    }
}
pub(super) struct Batch {
    changes: Changes,
    epochs: std::collections::BTreeSet<u64>,
}
impl Changes {
    pub(super) fn batch(mut self, snapshot: &Snapshot) -> io::Result<(Batch, Option<Self>)> {
        let mut epochs = Default::default();
        let mut remainder = None;
        if let Some(mut scoped) = self.scoped.take() {
            let (selected, more) = scoped.take_batch(&snapshot.prefix, snapshot.clock, &|| snapshot.check())?;
            epochs = selected;
            if more { remainder = Some(Self { scoped: Some(scoped), ..Default::default() }); }
        }
        Ok((Batch { changes: self, epochs }, remainder))
    }

}
impl Batch {
    pub(super) fn impact(&self, epoch: u64, entry: Option<&RegisteredEpoch>) -> super::bundles::Impact {
        use super::bundles::Impact;
        if self.epochs.contains(&epoch) { return Impact::From(SessionTimeUs(i64::MIN)); }
        let changes = self.changes;
        let mut earliest = None;
        if let Some(entry) = entry {
            if changes.registrations.is_some_and(|(first, last)|
                (first..=last).contains(&entry.opened) || (first..=last).contains(&entry.updated)) {
                return Impact::From(SessionTimeUs(i64::MIN));
            }
            if let Some((at, generation)) = changes.attempt
                && entry.opened <= generation && entry.value.source == SelectedSourceKind::Ordinary {
                let end = if entry.updated > generation { SessionTimeUs(i64::MAX) }
                    else { entry.value.end.unwrap_or(SessionTimeUs(i64::MAX)) };
                if end > at && end > entry.value.start { earliest = Some(at); }
            }
        }
        earliest.map_or(Impact::Unchanged, Impact::From)
    }
}
#[derive(Default)]
struct Counts { grant_impact_rows: u64, global_loss: u64, global_unknown: u64 }
impl Builder {
    fn ingest(&mut self, epochs: &Epochs, prefix: &crate::package::revocation::journal::Provisional<Raw>,
        check: &dyn Fn() -> io::Result<()>, changes: &mut Option<Changes>) -> io::Result<()> {
        crate::platform::windows::trace_result!(HistoryIngest, [0; 3], {
        let old_revision = self.store.revision();
        let clock = self.store.clock();
        let start = self.store.native_cursor();
        let mut grant_bounds = self.grant_bounds;
        let revision = prefix.revision();
        let mut candidate = None;
        let result = self.store.advance_with(prefix, &mut |read_change| {
            let mut received = old_revision;
            let mut scoped_through = None;
            let mut attempt_change: Option<(SessionTimeUs, u64, Option<Bounds>)> = None;
            while let Some(change) = read_change()? {
                received = received.checked_add(1).ok_or_else(invalid)?;
                if change.observation.evidence.revision != received { return Err(invalid()); }
                #[cfg(feature = "dev-log")]
                super::super::video_diagnostics::owner_record(super::super::video_diagnostics::Stage::HistoryChange,
                    std::time::Duration::ZERO, [0, 0, received]);
                // This revision was journaled, but the foreground observer kept
                // the existing decision. No epoch or published media is affected.
                if change.observation.unchanged() { continue; }
                if let Some(grant) = change.observation.observed_grant() {
                    let bounds = grant_bounds.get_or_insert(grant);
                    bounds.earliest = bounds.earliest.min(grant.earliest);
                    bounds.latest = bounds.latest.max(grant.latest);
                }
                match change.observation.evidence.scope {
                    Scope::Admission(_) if change.stable => continue,
                    Scope::Admission(_) => scoped_through = Some(received),
                    Scope::Attempt => {
                        let at = change.observation.evidence.bounds.earliest;
                        let first = attempt_change.map_or(at, |(first, _, _)| first.min(at));
                        attempt_change = Some((first, received, grant_bounds));
                        match change.global {
                            Some(incremental::GlobalReason::EventLoss) => self.counts.global_loss = self.counts.global_loss.checked_add(1).ok_or_else(invalid)?,
                            Some(incremental::GlobalReason::UnknownSourceTime) => self.counts.global_unknown = self.counts.global_unknown.checked_add(1).ok_or_else(invalid)?,
                            None => {},
                        }

                    }
                }
            }
            if received != revision { return Err(invalid()); }
            if let Some(through) = scoped_through {
                Changes::include(&mut candidate, Changes {
                    scoped: Some(incremental::ScopedChanges { start, through }), ..Default::default() });
            }
            if let Some((at, changed_revision, prior_grants)) = attempt_change {
                // A grant can move the impact earlier only if it began before at
                // and its observation ended at or after at.
                let impact = if prior_grants.is_some_and(|bounds| bounds.earliest < at && at <= bounds.latest) {
                    let (impact, scanned) = incremental::grant_impact_start(prefix, clock, at, changed_revision, check)?;
                    self.counts.grant_impact_rows = self.counts.grant_impact_rows.checked_add(scanned).ok_or_else(invalid)?;
                    impact
                } else { at };
                // Only periods starting after the impact and its immediate predecessor
                // can intersect it. Sparse epoch numbers do not affect that ordering.
                for entry in epochs.entries.values().rev() {
                    let period = entry.value;
                    if period.source == SelectedSourceKind::Ordinary
                        && period.end.is_none_or(|end| end > impact && end > period.start) {
                        Changes::include(&mut candidate, Changes {
                            attempt: Some((impact, epochs.revision)), ..Default::default() });
                        break;
                    }
                    if period.start <= impact { break; }
                }
            }
            Ok(())
        }, check);
        if result.is_ok() {
            self.grant_bounds = grant_bounds;
            if let Some(next) = candidate { Changes::include(changes, next); }
        }
        result
        })
    }
}
