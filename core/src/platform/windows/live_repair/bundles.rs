//! The correction worker prepares verified replacements; Frames installs them against its current journal.
use super::*;
use crate::package::{ArtifactKind, metadata::{SegmentSummary, MediaFragment},
    revocation::rows::Rows};
use crate::protocol::{MonitorId, SegmentId};

use crate::package::journal::ReadablePrefix;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Impact { Unchanged, From(SessionTimeUs) }
#[derive(Default)]
pub(super) struct MonitorMedia {
    last: u32,
    published: Vec<SegmentSummary>,
}

/// Resume by sequence when a journal rewrite has changed byte positions.
#[derive(Clone, Copy, Default)]
struct Cursor { seq: u64, bytes: u64, version: u64 }
impl Cursor {
    fn locate(&mut self, owner: &Handle, version: u64, end: ReadablePrefix) -> io::Result<()> {
        if self.version != version {
            self.bytes = Rows::after_sequence(&frames(owner.root()), self.seq, end, &|| owner.check())?;
            self.version = version;
        }
        Ok(())
    }
}

pub(super) struct Candidate {
    summary: SegmentSummary,
    first: Cursor,
    end: Cursor,
    count: u64,
    leading_tail: bool,
    withdrawn: bool,
    latest: SessionTimeUs,
}
impl Candidate {
    fn rows(&self, owner: &Handle) -> io::Result<Rows> {
        Rows::resume_prefix(&frames(owner.root()), self.first.seq, self.first.bytes,
            ReadablePrefix { rows: self.end.seq, bytes: self.end.bytes })
    }
}

/// Each monitor emits a contiguous sequence of pictures in a physical segment.
/// Interleaved rows from other monitors need at most one open group per lane.
#[derive(Default)]
pub(super) struct Scan {
    cursor: Cursor,
    starts_inside_journal: bool,
    open: BTreeMap<MonitorId, Option<Candidate>>,
}
impl Scan {
    pub(super) fn next(&mut self, owner: &Handle, version: u64, prefix: ReadablePrefix, through: u64,
        withdrawals: bool, reader: &mut Option<Rows>) -> io::Result<Option<Candidate>> {
        self.cursor.locate(owner, version, prefix)?;
        if through > prefix.rows || self.cursor.seq > through { return Err(invalid()); }
        if self.cursor.seq == through { return Ok(None); }
        let rows = match reader {
            Some(rows) => rows,
            None => reader.insert(Rows::resume_prefix(&frames(owner.root()), self.cursor.seq, self.cursor.bytes, prefix)?),
        };
        while self.cursor.seq < through {
            let first = self.cursor;
            let row = rows.next(&|| owner.check())?.ok_or_else(invalid)?;
            self.cursor.seq += 1;
            self.cursor.bytes = self.cursor.bytes.checked_add(rows.last_size()).ok_or_else(invalid)?;
            if self.cursor.seq == prefix.rows && self.cursor.bytes != prefix.bytes { return Err(invalid()); }
            if row.get("encoded").is_none() && row["kind"].as_str().is_some() { continue; }
            if !row["encoded"].as_bool().ok_or_else(invalid)? { continue; }
            let source: SelectedSourceKind = serde_json::from_value(row["capture_source"].clone()).map_err(io::Error::other)?;
            if source != SelectedSourceKind::Ordinary { continue; }
            let monitor: MonitorId = serde_json::from_value(row["monitor"].clone()).map_err(io::Error::other)?;
            let segment: SegmentId = serde_json::from_value(row["segment"].clone()).map_err(io::Error::other)?;
            let index = row["frame_in_segment"].as_u64().ok_or_else(invalid)?;
            let bounds = repair::capture_bounds(serde_json::from_value(row["source_t_us"].clone()).map_err(io::Error::other)?,
                serde_json::from_value(row["source_uncertainty_us"].clone()).map_err(io::Error::other)?)?;
            // Only the first observed group on a retry lane may start mid-segment.
            let leading_tail = index != 0 && self.starts_inside_journal && !self.open.contains_key(&monitor);
            if index == 0 || leading_tail {
                let registry = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
                let media = &registry.media.get(&monitor).ok_or_else(invalid)?.published;
                let entry = media.binary_search_by_key(&segment, |item| item.segment).map_err(|_| invalid())?;
                let summary = media[entry].clone();
                let lane = self.open.entry(monitor).or_default();
                if lane.is_some() { return Err(invalid()); }
                *lane = Some(Candidate { summary, first, end: first, count: index,
                    leading_tail, withdrawn: false, latest: bounds.latest });
            }
            let lane = self.open.get_mut(&monitor).ok_or_else(invalid)?;
            let group = lane.as_mut().ok_or_else(invalid)?;
            let encoding = group.summary.encoding.as_ref().ok_or_else(invalid)?;
            if group.summary.segment != segment || group.count != index || Some(encoding.admission_epoch.0) != row["admission_epoch"].as_u64()
                || group.summary.frame_count > encoding.capacity.segment_pictures { return Err(invalid()); }
            if index >= group.summary.frame_count { return Err(invalid()); }
            group.count += 1;
            group.latest = group.latest.max(bounds.latest);
            if withdrawals && !group.leading_tail && !group.withdrawn {
                group.withdrawn = owner.image_withdrawn(serde_json::from_value(row["frame_id"].clone()).map_err(io::Error::other)?);
            }
            if group.count == group.summary.frame_count {
                let mut complete = lane.take().ok_or_else(invalid)?;
                if complete.leading_tail { continue; }
                complete.first.locate(owner, version, prefix)?;
                complete.end = self.cursor;
                return Ok(Some(complete));
            }
        }
        Ok(None)
    }
}

#[derive(Default)]
struct Pending {
    range: Option<(Cursor, u64)>,
    wait: WaitFor,
}
impl Pending {
    fn add(&mut self, candidate: &Candidate, wait: WaitFor) {
        self.wait.merge(wait);
        let (first, last) = self.range.get_or_insert((candidate.first, candidate.end.seq));
        if candidate.first.seq <= first.seq { *first = candidate.first; }
        *last = (*last).max(candidate.end.seq);
    }
}

#[derive(Default)]
struct Review {
    scan: Scan,
    through: u64,
    changes: Option<cache::Batch>,
    withdrawals: bool,
    retry: Option<(Cursor,u64)>,
    last_impact: Option<(u64,Impact)>,
}
impl Review {
    fn selects(&mut self, epochs: &Epochs, candidate: &Candidate) -> io::Result<bool> {
        if candidate.withdrawn || self.retry.is_some_and(|(first,last)| first.seq <= candidate.first.seq && candidate.end.seq <= last) {
            return Ok(true);
        }
        let Some(range) = &self.changes else { return Ok(false); };
        let epoch = candidate.summary.encoding.as_ref().ok_or_else(invalid)?.admission_epoch.0;
        let change = match self.last_impact {
            Some((prior, change)) if prior == epoch => change,
            _ => {
                let found = range.impact(epoch, epochs.entries.get(&AdmissionEpoch(epoch)));
                self.last_impact = Some((epoch, found));
                found
            }
        };
        Ok(match change {
            Impact::Unchanged => false,
            Impact::From(at) => {
                // Both verified MP4 endpoints can differ from their journal times
                // by Gate 2 tolerance. Include the display permission guard too.
                at <= candidate.latest || at < repair::segment_display_bound(&candidate.summary)?
            }
        })
    }
}

#[derive(Default)]
pub(super) struct Progress {
    fresh: Scan,
    review: Option<Review>,
    pending: Pending,
    epoch_revision: u64,
    #[cfg(test)] pub(super) fixture_history: cache::History,
    capture: u64,
    #[cfg(test)] pub pending_rows: u64,
}
impl Progress {
    pub(super) fn ready(&self, owner: &Handle, epochs: &Epochs) -> bool {
        let state = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        self.review.is_some() || state.frames.is_some() && (epochs.changes.is_some() || self.capture != owner.capture_revision()
            || self.pending.wait.epoch_registration && self.epoch_revision != epochs.revision
            || state.frames.is_some_and(|prefix| self.fresh.cursor.seq < prefix.rows))
    }
}
pub(super) fn process(owner: &Handle, snapshot: &Snapshot, progress: &mut Progress, epochs: &mut Epochs) -> io::Result<WaitFor> {
    if owner.applying() { return Ok(progress.pending.wait); }
    let (version, prefix, changes) = {
        let state = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(prefix) = state.frames else { return Ok(WaitFor::default()); };
        // Finish a finite correction before taking the next invalidation. The
        // existing owner mailbox coalesces later changes while media is encoded.
        let changes = if progress.review.is_none() { epochs.changes.take() } else { None };
        (state.frames_version, prefix, changes)
    };
    if progress.review.is_none() {
        let changes = if let Some(changes) = changes {
            let (batch, remainder) = changes.batch(snapshot)?;
            if let Some(remainder) = remainder {
                cache::Changes::include(&mut epochs.changes, remainder);
            }
            Some(batch)
        } else { None };
        let capture = owner.capture_revision();
        let withdrawals = capture != progress.capture;
        let wait = progress.pending.wait;
        let retry = wait.reached(Some(snapshot.fence))
            || wait.epoch_registration && progress.epoch_revision != epochs.revision;
        if changes.is_some() || withdrawals || retry {
            let retry = if retry { std::mem::take(&mut progress.pending).range } else { None };
            let (cursor, last) = if changes.is_some() || withdrawals {
                (Cursor { seq: 0, bytes: 0, version }, progress.fresh.cursor.seq)
            } else {
                // Scan::next relocates this cursor by sequence only after a journal rewrite.
                retry.ok_or_else(invalid)?
            };
            progress.review = Some(Review { scan: Scan { cursor, starts_inside_journal: cursor.seq != 0, ..Default::default() }, through: last, changes,
                withdrawals, retry, last_impact: None });
        }
        progress.capture = capture;
        progress.epoch_revision = epochs.revision;
    }
    // The buffered reader belongs to one scan of this published prefix.
    let mut reader = None;
    let mut next = || loop {
        let candidate = if let Some(review) = &mut progress.review {
            let Some(candidate) = review.scan.next(owner, version, prefix, review.through, review.withdrawals, &mut reader)? else {
                reader = None;
                progress.review = None;
                continue;
            };
            #[cfg(test)] { progress.pending_rows += 1; }
            if !review.selects(epochs, &candidate)? { continue; }
            candidate
        } else {
            let Some(candidate) = progress.fresh.next(owner, version, prefix, prefix.rows, false, &mut reader)? else { return Ok(None); };
            candidate
        };
        let original = &candidate.summary;
        let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
        let Some(epoch) = epochs.get(encoding.admission_epoch) else {
            progress.pending.add(&candidate, WaitFor::epoch());
            continue;
        };
        let pending = WaitFor::capture(candidate.latest, snapshot.fence, epoch.end)?;
        if pending.pending() { progress.pending.add(&candidate, pending); continue; }
        let pictures = repair::current_pictures(owner.root(), candidate.rows(owner)?, original, &|| owner.check())?;
        let pending = WaitFor::time(pictures.display_through, snapshot.fence, epoch.end);
        if pending.pending() { progress.pending.add(&candidate, pending); continue; }
        // This worker applies lifecycle events between correction passes.
        let current = owner.snapshot(snapshot.stop_sensitive)?;
        let end = epoch.end.unwrap_or(snapshot.fence).min(snapshot.fence).min(current.fence);
        let span = Span::new(epoch.start, end).ok_or_else(invalid)?;
        let domain = Domain { epoch: epoch.epoch.0, source: epoch.source, span };
        return Ok(Some((candidate.summary, pictures, current, domain)));
    };
    let mut job = next()?;
    let directory = owner.0.root.join("video-source");
    while let Some((original, pictures, current, domain)) = job.take() {
        let revision = current.prefix.revision();
        // Keep only this prefix's source order and the current admission's
        // resolved views. Each segment still has its own cutoff and seeds.
        let prefix = &current.prefix;
        let clock = current.clock;
        let mut pending = Some((original, pictures, domain));
        job = prefix.with_source(clock, &directory, &|| snapshot.check(), |source| {
            while let Some((_, _, domain)) = &pending {
                let epoch = domain.epoch;
                let following = source.with_resolved(epoch, &directory.join("resolved"), &|| snapshot.check(), |ordered| {
                    while let Some((original, pictures, domain)) = pending.take() {
                        if process_one(owner, snapshot, &original, pictures, domain, ordered)? { break; }
                        let Some((original, pictures, current, domain)) = next()? else { break; };
                        if current.prefix.revision() != revision || domain.epoch != epoch {
                            return Ok(Some((original, pictures, current, domain)));
                        }
                        pending = Some((original, pictures, domain));
                    }
                    Ok(None)
                })?;
                let Some((original, pictures, current, domain)) = following else { break; };
                if current.prefix.revision() != revision { return Ok(Some((original, pictures, current, domain))); }
                pending = Some((original, pictures, domain));
            }
            Ok(None)
        })?;
    }
    Ok(progress.pending.wait)
}

fn media(root: &Path, monitor: MonitorId, segment: SegmentId) -> PathBuf {
    root.join(ArtifactKind::VideoSegment { monitor, segment }.relative_uri())
}
fn frames(root: &Path) -> PathBuf { root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri()) }
impl Handle {
    /// Capture and correction both choose public file names from this sequence.
    /// The caller's floor includes any media opened before this owner took over.
    pub fn next_segment(&self, monitor: MonitorId, floor: u32) -> io::Result<SegmentId> {
        let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        let last = &mut registry.media.entry(monitor).or_default().last;
        *last = (*last).max(floor).checked_add(1)
            .ok_or_else(|| technical_error(io::ErrorKind::InvalidData, "The MP4 segment index overflowed"))?;
        Ok(SegmentId(*last))
    }

    pub(in crate::platform::windows) fn record_segment(&self, segment: SegmentSummary) -> io::Result<()> {
        let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        let entries = &mut registry.media.entry(segment.monitor).or_default().published;
        let at = entries.binary_search_by_key(&segment.segment, |item| item.segment).err().ok_or_else(invalid)?;
        entries.insert(at, segment);
        Ok(())
    }

    /// Final report (also used on journal failure). No file access occurs while
    /// holding the inventory, and outstanding correction readers retain access.
    pub(in crate::platform::windows) fn collect_segments(&self, video: &mut [MonitorVideo]) {
        let registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        for monitor in video {
            if let Some(media) = registry.media.get(&monitor.monitor) {
                monitor.segments.extend_from_slice(&media.published);
                monitor.segments.sort_by_key(|item| item.segment);
            }
        }
    }

    pub fn register_written_video<'a>(&self,
        segments: impl IntoIterator<Item = (&'a SegmentSummary, &'a [super::super::slots::Row])>,
        version: u64, prefix: ReadablePrefix) -> Result<(), super::super::ProbeError> {
        let written = (|| -> io::Result<()> {
            let mut segments = segments.into_iter().peekable();
            if segments.peek().is_none() { return Err(invalid()); }
            for (summary, index) in segments {
                self.check()?;
                if !media(self.root(), summary.monitor, summary.segment).is_file() { return Err(invalid()); }
                let epoch = summary.encoding.as_ref().ok_or_else(invalid)?.admission_epoch;
                if index.is_empty() || index.len() as u64 != summary.frame_count
                    || index.iter().enumerate().any(|(i,row)| !row.encoded || row.capture_source != Some(SelectedSourceKind::Ordinary)
                        || row.admission_epoch != epoch || row.frame_id.is_none_or(|id| id.monitor != summary.monitor)
                        || row.segment != Some(summary.segment) || row.frame_in_segment != Some(i as u64)) {
                    return Err(invalid());
                }
            }
            let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            if registry.closed || version != registry.frames_version
                || registry.frames.is_some_and(|prior| prior.rows > prefix.rows || prior.bytes > prefix.bytes) { return Err(invalid()); }
            registry.frames = Some(prefix);
            drop(registry);
            self.wake();
            Ok(())
        })();
        written.map_err(|error| self.failure(error))
    }
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_segment_rows(&self, monitor: MonitorId, segment: SegmentId) -> io::Result<(u64, Rows)> {
        let (version, prefix) = {
            let state = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            (state.frames_version, state.frames.ok_or_else(invalid)?)
        };
        let mut scan = Scan::default();
        let mut reader = None;
        while let Some(candidate) = scan.next(self, version, prefix, prefix.rows, false, &mut reader)? {
            if candidate.summary.monitor == monitor && candidate.summary.segment == segment {
                return Ok((candidate.first.seq, candidate.rows(self)?));
            }
        }
        Err(invalid())
    }
    pub fn failure(&self, error: io::Error) -> super::super::ProbeError {
        let error = super::super::io_error("Maintain live correction ownership", error);
        self.0.worker.report_fault(crate::session::fault::FaultReport::attempt(
            &error.to_error(crate::package::diagnostics::FailureComponent::Video)));
        error
    }
}

/// Evaluate the actual current physical segment. Its picture range, admission,
/// authorizations and replacement identities are never recovered from sidecars.
fn process_one(owner: &Handle, snapshot: &Snapshot, original: &SegmentSummary,
    pictures: repair::CurrentPictures, domain: Domain, ordered: &crate::package::revocation::journal::Ordered) -> io::Result<bool> {
    let stage = owner.0.root.join("video-stage");
    fs::create_dir(&stage)?;
    let monitor = original.monitor;
    let mut next_id = original.segment.0;
    let repaired = repair::stage_current_segment(owner.root(), &stage, pictures, original, domain,
        |requests| crate::package::revocation::history::PermissionBatch::for_live_requests(domain, ordered, requests, &|| snapshot.check()),
        &owner.0.worker, &mut next_id, |id, captured| owner.withdraw_capture(id, captured), |id| Ok(owner.image_withdrawn(id)))?;
    let Some(mut replacements) = repaired.segments else {
        fs::remove_dir_all(&stage)?;
        return Ok(false);
    };
    let mut mapping = repaired.mapping;
    let mut installed = Vec::new();
    let mut ids = std::collections::BTreeMap::new();
    let obsolete = original.segment;
    for segment in &mut replacements {
        let local = segment.segment;
        let canonical = owner.next_segment(monitor, local.0.saturating_sub(1))?;
        ids.insert(local, canonical);
        installed.push((local, canonical));
        segment.segment = canonical;
    }
    replacements.sort_by_key(|item| item.segment);
    for part in mapping.iter_mut().filter_map(|(_, part)| part.as_mut()) {
        part.segment = *ids.get(&part.segment).ok_or_else(invalid)?;
    }
    let job = Prepared {
        _lease: owner.0.worker.media_repair_scope()?, owner: owner.clone(), stage, monitor, obsolete, installed, mapping,
        replacements,
    };
    owner.submit(job)?;
    Ok(true)
}

/// A single verified job carries the exact old row identities and all replacement media.
pub(in crate::platform::windows) struct Prepared {
    _lease: super::super::controller::MediaRepairLease,
    owner: Handle,
    monitor: MonitorId,
    stage: PathBuf,
    obsolete: SegmentId,
    installed: Vec<(SegmentId, SegmentId)>,
    mapping: Vec<(u64, Option<MediaFragment>)>,
    replacements: Vec<SegmentSummary>,
}

impl Prepared {
    pub(in crate::platform::windows) fn apply(mut self, file: crate::package::journal::JournalFile,
        video: &mut [MonitorVideo]) -> io::Result<crate::package::journal::JournalFile> {
        let owner = &self.owner;
        let check = || owner.check();
        check()?;
        let monitor = self.monitor;
        {
            let registry = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            let entries = &registry.media.get(&monitor).ok_or_else(invalid)?.published;
            if entries.binary_search_by_key(&self.obsolete, |item| item.segment).is_err() { return Err(invalid()); }
        }
        if self.mapping.last().is_some_and(|(seq, _)| *seq > file.summary().rows) { return Err(invalid()); }
        let mut mapping = self.mapping.into_iter().peekable();
        for &(local, canonical) in &self.installed {
            check()?;
            let target = media(owner.root(), monitor, canonical);
            if target.try_exists()? { return Err(invalid()); }
            fs::rename(media(&self.stage, monitor, local), target)?;
        }
        repair::reset_frame_counts(video);
        let mut corrected = file.rewrite(&frames(owner.root()).with_extension("live.pending"), |row| {
            let seq = row["seq"].as_u64().ok_or_else(invalid)?;
            let fragment = mapping.next_if(|(expected, _)| *expected == seq).map(|(_, part)| part);
            let targeted = if row["encoded"] == true {
                let lane: MonitorId = serde_json::from_value(row["monitor"].clone()).map_err(io::Error::other)?;
                let prior: SegmentId = serde_json::from_value(row["segment"].clone()).map_err(io::Error::other)?;
                lane == monitor && self.obsolete == prior
            } else { false };
            // A tail row referencing the old media without a prepared mapping
            // would become dangling after cleanup. Reject it before replacement.
            if targeted != fragment.is_some() { return Err(invalid()); }
            if let Some(part) = fragment {
                match part { Some(fragment) => repair::replace_frame_mapping(row, &fragment)?, None => repair::withdraw_frame(row)? }
            }
            repair::count_frame(row, video)
        }, &check).map_err(io::Error::other)?;
        let summary = video.iter_mut().find(|item| item.monitor == monitor).ok_or_else(invalid)?;
        {
            let mut registry = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            let entries = &mut registry.media.get_mut(&monitor).ok_or_else(invalid)?.published;
            entries.retain(|item| self.obsolete != item.segment);
            entries.append(&mut self.replacements);
            entries.sort_by_key(|item| item.segment);
        }
        summary.repaired_samples = Some(summary.encoded);
        let prefix = corrected.readable_prefix().map_err(io::Error::other)?;
        check()?;
        fs::remove_file(media(owner.root(), monitor, self.obsolete))?;
        fs::remove_dir_all(&self.stage)?;
        let mut state = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        state.frames = Some(prefix);
        state.frames_version = corrected.rewrite_version();
        state.applying = false;
        drop(state);
        owner.wake();
        Ok(corrected)
    }
}
