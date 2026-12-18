//! Accepted native journal prefix and bounded changes for Video and PNG.
use super::*;
use std::io::{Seek, SeekFrom};
use crate::protocol::ClockOrigin;
use super::super::{raw::Raw, rows::PngReader, timeline::Scope};
fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "Invalid incremental accepted history") }
#[cfg(feature = "dev-log")]
pub(crate) enum GlobalReason { UnknownSourceTime, EventLoss }
pub(crate) struct Change {
    pub(crate) observation: Observation, pub(crate) stable: bool,
    #[cfg(feature = "dev-log")]
    pub(crate) global: Option<GlobalReason>,
}

pub(crate) struct Store {
    clock: ClockOrigin,
    cursor: NativeCursor,
    source: Option<PathBuf>,
    #[cfg(any(test, feature = "dev-log"))]
    normalized: u64,
}
impl Store {
    pub(crate) fn live(clock: ClockOrigin) -> Self {
        Self { clock, cursor: NativeCursor { revision: 0, offset: 0, previous: None }, source: None,
            #[cfg(any(test, feature = "dev-log"))] normalized: 0 }
    }
    pub(crate) fn clock(&self) -> ClockOrigin { self.clock }
    pub(crate) fn revision(&self) -> u64 { self.cursor.revision }
    pub(crate) fn native_cursor(&self) -> NativeCursor { self.cursor }
    #[cfg(any(test, feature = "dev-log"))]
    pub(crate) fn normalized(&self) -> u64 { self.normalized }

    pub(crate) fn advance_with(&mut self, prefix: &Provisional<Raw>,
        prepare: &mut dyn FnMut(&mut dyn FnMut() -> io::Result<Option<Change>>) -> io::Result<()>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        self.advance_rows(prefix, None, prepare, check, Ok::<Raw, io::Error>)
    }

    // PNG replaces a source sort that also checked the journal sequence.
    // Preserve that check without first materializing each row as JSON Value.
    pub(crate) fn advance_png(&mut self, prefix: &Provisional<Raw>, reader: &mut PngReader,
        prepare: &mut dyn FnMut(&mut dyn FnMut() -> io::Result<Option<Change>>) -> io::Result<()>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        self.advance_rows(prefix, Some(reader), prepare, check, |row: super::super::raw::NativeRow| {
            let seq = row.seq.ok_or_else(invalid)?;
            let raw = Raw::try_from(row).map_err(|_| invalid())?;
            if seq != raw.revision { return Err(invalid()); }
            Ok(raw)
        })
    }

    fn advance_rows<T: serde::de::DeserializeOwned>(&mut self, prefix: &Provisional<Raw>, reader: Option<&mut PngReader>,
        prepare: &mut dyn FnMut(&mut dyn FnMut() -> io::Result<Option<Change>>) -> io::Result<()>,
        check: &dyn Fn() -> io::Result<()>, decode: impl Fn(T) -> io::Result<Raw>) -> io::Result<()> {
        check()?;
        prefix.records.check()?;
        match &self.source {
            Some(path) if path != &prefix.records.path => return Err(invalid()),
            None => self.source = Some(prefix.records.path.clone()),
            _ => {}
        }
        let mut next = self.cursor;
        let revision = prefix.revision();
        if revision < next.revision { return Err(invalid()); }
        if revision == next.revision {
            return if next.offset == prefix.bytes { Ok(()) } else { Err(invalid()) };
        }
        check()?;
        let owned;
        let file = match reader {
            Some(reader) => reader.file(&prefix.records.path)?,
            None => {
                owned = File::open(&prefix.records.path)?;
                &owned
            }
        };
        let mut rows = Records::<T, _>::from_reader(file, check);
        rows.reader.seek(SeekFrom::Start(next.offset))?;
        prepare(&mut || {
            check()?;
            if next.revision == revision { return Ok(None); }
            let raw = decode(rows.read()?.ok_or_else(invalid)?)?;
            next.revision = next.revision.checked_add(1).ok_or_else(invalid)?;
            let change = Change::consume(raw, self.clock, next.revision, &mut next.previous)?;
            #[cfg(any(test, feature = "dev-log"))]
            { self.normalized = self.normalized.saturating_add(1); }
            Ok(Some(change))
        })?;
        next.offset = rows.reader.stream_position()?;
        if next.revision != revision || next.offset != prefix.bytes { return Err(invalid()); }
        check()?;
        prefix.records.check()?;
        self.cursor = next;
        Ok(())
    }
}
impl Change {
    fn consume(raw: Raw, clock: ClockOrigin, revision: u64, previous: &mut Option<Raw>) -> io::Result<Self> {
        let observation = raw.normalize(clock).ok_or_else(invalid)?;
        if observation.evidence.revision != revision { return Err(invalid()); }
        let stable = stable_read(*previous, raw);
        if !observation.unchanged() { *previous = Some(raw); }
        #[cfg(feature = "dev-log")]
        let global = match raw.source {
            super::super::raw::Source::Loss { .. } => Some(GlobalReason::EventLoss),
            super::super::raw::Source::Transition { bounds: None, .. } => Some(GlobalReason::UnknownSourceTime),
            _ => None,
        };
        Ok(Self { observation, stable, #[cfg(feature = "dev-log")] global })
    }
}
#[derive(Clone, Copy)]
pub(crate) struct NativeCursor {
    revision: u64,
    offset: u64,
    previous: Option<Raw>,
}
#[derive(Clone, Copy)]
pub(crate) struct ScopedChanges { pub start: NativeCursor, pub through: u64 }
impl ScopedChanges {
    pub(crate) fn merge(self, other: Self) -> Self {
        Self { start: if self.start.revision <= other.start.revision { self.start } else { other.start },
            through: self.through.max(other.through) }
    }
    pub(crate) fn take_batch(&mut self, prefix: &Provisional<Raw>, clock: ClockOrigin,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<(std::collections::BTreeSet<u64>, bool)> {
        let checkpoint = || { check()?; prefix.records.check() };
        let mut rows = Records::<Raw>::open_checked(&prefix.records.path, &checkpoint)?;
        rows.reader.seek(SeekFrom::Start(self.start.offset))?;
        let mut epochs = std::collections::BTreeSet::new();
        while self.start.revision < self.through && epochs.len() < CHUNK_RECORDS {
            let raw = rows.read()?.ok_or_else(invalid)?;
            self.start.revision = self.start.revision.checked_add(1).ok_or_else(invalid)?;
            let change = Change::consume(raw, clock, self.start.revision, &mut self.start.previous)?;
            if let Scope::Admission(epoch) = change.observation.evidence.scope
                && !change.stable { epochs.insert(epoch); }
        }
        self.start.offset = rows.reader.stream_position()?;
        checkpoint()?;
        Ok((epochs, self.start.revision < self.through))
    }
}
fn stable_read(previous: Option<Raw>, next: Raw) -> bool {
    use super::super::raw::Source;
    let Some(previous) = previous else { return false; };
    match (previous.source, next.source) {
        (Source::Snapshot { read: old, admission: a, permission: p, generation: g },
         Source::Snapshot { read: new, admission: b, permission: q, generation: h }) =>
            a == b && old.clock == new.clock && new.before >= old.after
                && g == h && p.map(|p| p.earliest) == q.map(|q| q.earliest),
        _ => false,
    }
}
pub(crate) fn grant_impact_start(prefix: &Provisional<Raw>, clock: ClockOrigin, at: SessionTimeUs, changed_revision: u64,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<(SessionTimeUs, u64)> {
    prefix.records.check()?;
    if changed_revision == 0 || changed_revision > prefix.revision() { return Err(invalid()); }
    if at.0 == i64::MIN || changed_revision == 1 { return Ok((at, 0)); }
    let mut earliest = at;
    let mut rows = Records::<Raw>::open_checked(&prefix.records.path, check)?;
    for revision in 1..changed_revision {
        let raw = rows.read()?.ok_or_else(invalid)?;
        if raw.revision != revision || !raw.valid_for_append() { return Err(invalid()); }
        if !matches!(raw.source, super::super::raw::Source::Snapshot { permission: Some(_), .. }) { continue; }
        let row = raw.normalize(clock).ok_or_else(invalid)?;
        if let Some(grant) = row.observed_grant() && grant.latest >= at {
            earliest = earliest.min(grant.earliest);
        }
    }
    prefix.records.check()?;
    Ok((earliest, changed_revision - 1))
}

