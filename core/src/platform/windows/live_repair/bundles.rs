//! The correction worker prepares verified replacements; Frames installs them against its current journal.
use super::*;
use crate::package::{ArtifactKind, metadata::{SegmentSummary, MediaFragment},
    revocation::rows::Rows};
use crate::protocol::{MonitorId, SegmentId};

use crate::package::journal::ReadablePrefix;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Impact { Unchanged, From(SessionTimeUs) }
type Inventory = BTreeMap<(MonitorId, SegmentId), SegmentSummary>;

/// Resume by sequence when a journal rewrite has changed byte positions.
#[derive(Clone, Copy, Default)]
struct Cursor { seq: u64, bytes: u64, version: u64 }
impl Cursor {
    fn locate(&mut self, snapshot: &Snapshot, version: u64, end: ReadablePrefix) -> io::Result<()> {
        if self.version != version {
            self.bytes = Rows::after_sequence(&frames(snapshot.owner.root()), self.seq, end, &|| snapshot.check())?;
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
    withdrawn: Withdrawals,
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
    // Issued withdrawals matched to rows outside the live correction pass.
    sealed_withdrawals: Withdrawals,
    open: BTreeMap<MonitorId, Option<Candidate>>,
}
impl Scan {
    pub(super) fn next(&mut self, snapshot: &Snapshot, inventory: &Inventory, version: u64, prefix: ReadablePrefix, through: u64,
        withdrawn: impl Fn(crate::protocol::FrameId) -> bool, reader: &mut Option<Rows>) -> io::Result<Option<Candidate>> {
        let owner = &snapshot.owner;
        self.cursor.locate(snapshot, version, prefix)?;
        if through > prefix.rows || self.cursor.seq > through { return Err(invalid()); }
        if self.cursor.seq == through { return Ok(None); }
        let rows = match reader {
            Some(rows) => rows,
            None => reader.insert(Rows::resume_prefix(&frames(owner.root()), self.cursor.seq, self.cursor.bytes, prefix)?),
        };
        while self.cursor.seq < through {
            let first = self.cursor;
            let row = rows.next(&|| snapshot.check())?.ok_or_else(invalid)?;
            self.cursor.seq += 1;
            self.cursor.bytes = self.cursor.bytes.checked_add(rows.last_size()).ok_or_else(invalid)?;
            if self.cursor.seq == prefix.rows && self.cursor.bytes != prefix.bytes { return Err(invalid()); }
            if row.get("encoded").is_none() && row["kind"].as_str().is_some() { continue; }
            if !row["encoded"].as_bool().ok_or_else(invalid)? { continue; }
            let monitor: MonitorId = serde_json::from_value(row["monitor"].clone()).map_err(io::Error::other)?;
            let segment: SegmentId = serde_json::from_value(row["segment"].clone()).map_err(io::Error::other)?;
            let _source: SelectedSourceKind = serde_json::from_value(row["capture_source"].clone()).map_err(io::Error::other)?;
            // The readable journal prefix can outlive an evicted inventory
            // message. Only Frames owns the complete publication inventory.
            let Some(summary) = inventory.get(&(monitor, segment)) else {
                let id = serde_json::from_value(row["frame_id"].clone()).map_err(io::Error::other)?;
                if withdrawn(id) {
                    let captured = serde_json::from_value(row["source_t_us"].clone()).map_err(io::Error::other)?;
                    self.sealed_withdrawals.insert(id, captured);
                }
                continue;
            };
            let index = row["frame_in_segment"].as_u64().ok_or_else(invalid)?;
            let bounds = repair::capture_bounds(serde_json::from_value(row["source_t_us"].clone()).map_err(io::Error::other)?,
                serde_json::from_value(row["source_uncertainty_us"].clone()).map_err(io::Error::other)?)?;
            // Only the first observed group on a retry lane may start mid-segment.
            let leading_tail = index != 0 && self.starts_inside_journal && !self.open.contains_key(&monitor);
            if index == 0 || leading_tail {
                let lane = self.open.entry(monitor).or_default();
                if lane.is_some() { return Err(invalid()); }
                *lane = Some(Candidate { summary: summary.clone(), first, end: first, count: index,
                    leading_tail, withdrawn: Withdrawals::default(), latest: bounds.latest });
            }
            let lane = self.open.get_mut(&monitor).ok_or_else(invalid)?;
            let group = lane.as_mut().ok_or_else(invalid)?;
            let encoding = group.summary.encoding.as_ref().ok_or_else(invalid)?;
            if group.summary.segment != segment || group.count != index || Some(encoding.admission_epoch.0) != row["admission_epoch"].as_u64()
                || group.summary.frame_count > encoding.capacity.segment_pictures { return Err(invalid()); }
            if index >= group.summary.frame_count { return Err(invalid()); }
            group.count += 1;
            group.latest = group.latest.max(bounds.latest);
            if !group.leading_tail {
                let id = serde_json::from_value(row["frame_id"].clone()).map_err(io::Error::other)?;
                if withdrawn(id) {
                    let captured = serde_json::from_value(row["source_t_us"].clone()).map_err(io::Error::other)?;
                    group.withdrawn.insert(id, captured);
                }
            }
            if group.count == group.summary.frame_count {
                let mut complete = lane.take().ok_or_else(invalid)?;
                if complete.leading_tail { continue; }
                complete.first.locate(snapshot, version, prefix)?;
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
    withdrawals: Withdrawals,
    wait: WaitFor,
}
impl Pending {
    fn add(&mut self, candidate: &mut Candidate, wait: WaitFor) {
        self.wait.merge(wait);
        self.withdrawals.include(std::mem::take(&mut candidate.withdrawn));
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
    withdrawals: Option<Withdrawals>,
    retry: Option<(Cursor,u64)>,
    last_impact: Option<(u64,Impact)>,
}
impl Review {
    fn selects(&mut self, epochs: &Epochs, candidate: &Candidate) -> io::Result<bool> {
        if !candidate.withdrawn.is_empty() || self.retry.is_some_and(|(first,last)| first.seq <= candidate.first.seq && candidate.end.seq <= last) {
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
    inventory: Inventory,
    replacement_numbers: BTreeMap<MonitorId, u32>,
    prefix: Option<(u64, ReadablePrefix)>,
    active: Withdrawals,
    received: Withdrawals,
    issued_through: u64,
    installing: Withdrawals,
    installation: Option<Installation>,
    fresh: Scan,
    review: Option<Review>,
    pending: Pending,
    epoch_revision: u64,
    #[cfg(test)] pub(super) fixture_history: cache::History,
    #[cfg(test)] pub pending_rows: u64,
}
struct Installation {
    result: super::super::pipeline::channel::Receiver<BundleUpdate>,
    budget: InstallationBudget,
}

/// The correction owner and Frames each keep the bound in force at handoff.
struct InstallationBudget {
    suspend: super::super::pipeline::channel::Receiver<Instant>,
    deadline: Option<Instant>,
}

impl InstallationBudget {
    fn check(&mut self) -> io::Result<()> {
        if let Ok(at) = self.suspend.try_recv() {
            self.deadline = Some(self.deadline.map_or(at, |old| old.min(at)));
        }
        if self.deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(technical_error(io::ErrorKind::TimedOut, "The prepared Frames correction deadline expired"));
        }
        Ok(())
    }
}

impl Progress {
    #[cfg(test)]
    pub(super) fn fixture_installation(&mut self, owner: &Handle) -> io::Result<Option<WaitFor>> {
        Ok(self.installation_pending(owner)?.then_some(self.pending.wait))
    }

    pub(super) fn installation_pending(&mut self, owner: &Handle) -> io::Result<bool> {
        let Some(installation) = &mut self.installation else { return Ok(false); };
        let result = installation.result.try_recv();
        if result.is_ok() { owner.check()?; }
        installation.budget.check()?;
        if let Ok(result) = result {
            self.receive(result);
            self.installation = None;
            self.installing = Withdrawals::default();
            return Ok(false);
        }
        if installation.result.is_closed() && installation.result.is_empty() && !owner.0.worker.stop_requested() {
            return Err(technical_error(io::ErrorKind::BrokenPipe, "The prepared Frames correction ended without an installation result"));
        }
        Ok(true)
    }

    pub(super) fn installation_deadline(&self) -> Option<Instant> {
        self.installation.as_ref()?.budget.deadline
    }

    pub(super) fn receive(&mut self, update: BundleUpdate) {
        match update {
            BundleUpdate::Published(segment) => {
                self.inventory.insert((segment.monitor, segment.segment), segment);
            }
            BundleUpdate::Installed { monitor, obsolete, replacements, version, prefix } => {
                self.receive_prefix(version, prefix);
                self.inventory.remove(&(monitor, obsolete));
                for segment in replacements {
                    self.inventory.insert((monitor, segment.segment), segment);
                }
            }
            BundleUpdate::Prefix { version, prefix } => self.receive_prefix(version, prefix),
            BundleUpdate::PublishedWithdrawal { id, captured, through } => self.published_withdrawal(id, captured, through),
        }
    }

    fn receive_prefix(&mut self, version: u64, prefix: ReadablePrefix) {
        if self.prefix.is_none_or(|(old, prior)| (version, prefix.rows) >= (old, prior.rows)) {
            self.prefix = Some((version, prefix));
        }
    }

    pub(super) fn receive_withdrawal(&mut self, id: crate::protocol::FrameId, captured: SessionTimeUs) {
        self.received.insert(id, captured);
        self.active.insert(id, captured);
    }
    pub(super) fn published_withdrawal(&mut self, id: crate::protocol::FrameId, captured: SessionTimeUs, through: u64) {
        self.received.insert(id, captured);
        self.issued_through = self.issued_through.max(through);
    }

    pub(super) fn expire(&mut self, cutoff: SessionTimeUs) {
        self.active.expire(cutoff);
    }

    pub(super) fn finish(self, applying: bool) -> Withdrawals {
        let mut result = self.active;
        result.include(self.received);
        result.include(self.pending.withdrawals);
        if applying { result.include(self.installing); }
        result.include(self.fresh.sealed_withdrawals);
        if let Some(review) = self.review {
            result.include(review.scan.sealed_withdrawals);
            if let Some(marks) = review.withdrawals { result.include(marks); }
        }
        for group in self.fresh.open.into_values().flatten() {
            result.include(group.withdrawn);
        }
        result
    }

    pub(super) fn needs_service(&self, epochs: &Epochs) -> bool {
        // After handoff re-enter the installation branch before any idle park.
        // That branch consumes the result or waits with the original budget.
        if self.installation.is_some() { return true; }
        self.prefix.is_some() && (self.review.is_some() || epochs.changes.is_some() || !self.received.is_empty()
            || self.pending.wait.epoch_registration && self.epoch_revision != epochs.revision
            || self.prefix.is_some_and(|(_, prefix)| self.fresh.cursor.seq < prefix.rows))
    }
}
pub(super) fn process(owner: &Handle, snapshot: &Snapshot, progress: &mut Progress, epochs: &mut Epochs) -> io::Result<WaitFor> {
    // The owner resolves the previous installation before dispatching this pass.
    let (version, prefix, changes) = {
        let Some((version, prefix)) = progress.prefix else { return Ok(WaitFor::default()); };
        // Finish a finite correction before taking the next invalidation. The
        // existing owner mailbox coalesces later changes while media is encoded.
        let changes = if progress.review.is_none() { epochs.changes.take() } else { None };
        (version, prefix, changes)
    };
    if progress.review.is_none() {
        let changes = if let Some(changes) = changes {
            let (batch, remainder) = changes.batch(snapshot)?;
            if let Some(remainder) = remainder {
                cache::Changes::include(&mut epochs.changes, remainder);
            }
            Some(batch)
        } else { None };
        let received = std::mem::take(&mut progress.received);
        let has_received = !received.is_empty();
        let wait = progress.pending.wait;
        let retry = wait.reached(Some(snapshot.fence))
            || wait.epoch_registration && progress.epoch_revision != epochs.revision;
        if changes.is_some() || has_received || retry {
            let mut issued = received;
            let retry = if retry {
                let pending = std::mem::take(&mut progress.pending);
                issued.include(pending.withdrawals);
                pending.range
            } else { None };
            let withdrawals = (!issued.is_empty()).then_some(issued);
            let (cursor, last) = if changes.is_some() || has_received {
                let published = std::mem::take(&mut progress.issued_through);
                let through = if has_received { prefix.rows } else { progress.fresh.cursor.seq.max(published).min(prefix.rows) };
                (Cursor { seq: 0, bytes: 0, version }, through)
            } else {
                // Scan::next relocates this cursor by sequence only after a journal rewrite.
                retry.ok_or_else(invalid)?
            };
            progress.review = Some(Review { scan: Scan { cursor, starts_inside_journal: cursor.seq != 0, ..Default::default() }, through: last, changes,
                withdrawals, retry, last_impact: None });
        }
        progress.epoch_revision = epochs.revision;
    }
    // The buffered reader belongs to one scan of this published prefix.
    let mut reader = None;
    let mut next = || loop {
        let mut candidate = if let Some(review) = &mut progress.review {
            if let Some(candidate) = review.scan.next(snapshot, &progress.inventory, version, prefix, review.through,
                |id| progress.active.contains(id) || review.withdrawals.as_ref().is_some_and(|marks| marks.contains(id)), &mut reader)? {
                #[cfg(test)] { progress.pending_rows += 1; }
                if !review.selects(epochs, &candidate)? { continue; }
                candidate
            } else if progress.fresh.cursor.seq < review.through {
                // A publication can arrive before the ordinary scan reaches its
                // rows. Read that gap with the issued IDs still in scope.
                reader = None;
                let candidate = progress.fresh.next(snapshot, &progress.inventory, version, prefix, review.through,
                    |id| progress.active.contains(id) || review.withdrawals.as_ref().is_some_and(|marks| marks.contains(id)), &mut reader)?;
                reader = None;
                let Some(candidate) = candidate else { continue; };
                candidate
            } else {
                // A prefix can end in the middle of a segment on any lane.
                // Keep its matched IDs with the open group until Frames publishes
                // the remaining rows. A retry can start mid-group and does not
                // own that leading tail.
                for (monitor, reviewed) in std::mem::take(&mut review.scan.open) {
                    let Some(reviewed) = reviewed else { continue; };
                    if reviewed.leading_tail || reviewed.withdrawn.is_empty() { continue; }
                    if let Some(Some(open)) = progress.fresh.open.get_mut(&monitor)
                        && open.summary.segment == reviewed.summary.segment {
                        open.withdrawn.include(reviewed.withdrawn);
                    }
                }
                reader = None;
                progress.fresh.sealed_withdrawals.include(std::mem::take(&mut review.scan.sealed_withdrawals));
                progress.review = None;
                continue;
            }
        } else {
            let Some(candidate) = progress.fresh.next(snapshot, &progress.inventory, version, prefix, prefix.rows, |id| progress.active.contains(id), &mut reader)? else { return Ok(None); };
            candidate
        };
        let original = &candidate.summary;
        let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
        let Some(epoch) = epochs.get(encoding.admission_epoch) else {
            progress.pending.add(&mut candidate, WaitFor::epoch());
            continue;
        };
        let pending = WaitFor::capture(candidate.latest, snapshot.fence, epoch.end)?;
        if pending.pending() { progress.pending.add(&mut candidate, pending); continue; }
        let pictures = repair::current_pictures(owner.root(), candidate.rows(owner)?, original, &|| snapshot.check())?;
        let pending = WaitFor::time(pictures.display_through, snapshot.fence, epoch.end);
        if pending.pending() { progress.pending.add(&mut candidate, pending); continue; }
        // This worker applies lifecycle events between correction passes.
        let current = snapshot.refresh()?;
        let end = epoch.end.unwrap_or(snapshot.fence).min(snapshot.fence).min(current.fence);
        let span = crate::package::revocation::domains::closed_span(epoch.start, end)?;
        let domain = Domain { epoch: epoch.epoch.0, source: epoch.source, span };
        return Ok::<_, io::Error>(Some((candidate.summary, pictures, current, domain, candidate.withdrawn)));
    };
    let mut job = next()?;
    let directory = owner.0.root.join("video-source");
    while let Some((original, pictures, current, domain, issued)) = job.take() {
        let revision = current.prefix.revision();
        // Keep only this prefix's source order and the current admission's
        // resolved views. Each segment still has its own cutoff and seeds.
        let prefix = &current.prefix;
        let clock = current.clock;
        let mut pending = Some((original, pictures, domain, issued));
        job = prefix.with_source(clock, &directory, &|| snapshot.check(), |source| {
            while let Some((_, _, domain, _)) = &pending {
                let epoch = domain.epoch;
                let following = source.with_resolved(epoch, &directory.join("resolved"), &|| snapshot.check(), |ordered| {
                    while let Some((original, pictures, domain, issued)) = pending.take() {
                        if let Some((marks, installation)) = process_one(&mut progress.replacement_numbers, owner, snapshot, &original, pictures, domain, ordered, issued)? {
                            progress.installing = marks;
                            progress.installation = Some(installation);
                            break;
                        }
                        let Some((original, pictures, current, domain, issued)) = next()? else { break; };
                        if current.prefix.revision() != revision || domain.epoch != epoch {
                            return Ok(Some((original, pictures, current, domain, issued)));
                        }
                        pending = Some((original, pictures, domain, issued));
                    }
                    Ok(None)
                })?;
                let Some((original, pictures, current, domain, issued)) = following else { break; };
                if current.prefix.revision() != revision { return Ok(Some((original, pictures, current, domain, issued))); }
                pending = Some((original, pictures, domain, issued));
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
pub(super) fn next_replacement_segment(numbers: &mut BTreeMap<MonitorId, u32>, monitor: MonitorId) -> io::Result<SegmentId> {
    let last = numbers.entry(monitor).or_default();
    *last = last.checked_add(2)
        .ok_or_else(|| technical_error(io::ErrorKind::InvalidData, "The MP4 segment index overflowed"))?;
    Ok(SegmentId(*last))
}

impl Handle {
    pub(in crate::platform::windows) fn record_segment(&self, segment: SegmentSummary) -> io::Result<()> {
        self.0.mp4_updates.get().ok_or_else(invalid)?.send(BundleUpdate::Published(segment));
        Ok(())
    }

    /// The Frames owner has already released these packets and no longer owns
    /// their row buffers. Review exactly its latest advertised readable prefix.
    pub(in crate::platform::windows) fn withdraw_published_prefix(&self, id: crate::protocol::FrameId, captured: SessionTimeUs, through: u64) {
        if let Some(mp4) = self.0.mp4_updates.get() {
            mp4.send(BundleUpdate::PublishedWithdrawal { id, captured, through });
        }
    }

    pub fn register_written_video<'a, I>(&self, segments: I,
        version: u64, prefix: ReadablePrefix) -> Result<(), super::super::ProbeError>
    where I: IntoIterator<Item = (&'a SegmentSummary, &'a [super::super::slots::Row])>, I::IntoIter: Clone {
        let written = (|| -> io::Result<()> {
            let mut segments = segments.into_iter().peekable();
            if segments.peek().is_none() { return Err(invalid()); }
            for (summary, index) in segments.clone() {
                self.check()?;
                if !repair::segment_input(self.root(), summary).is_file() { return Err(invalid()); }
                let epoch = summary.encoding.as_ref().ok_or_else(invalid)?.admission_epoch;
                let source = index.first().and_then(|row| row.capture_source).ok_or_else(invalid)?;
                if index.len() as u64 != summary.frame_count
                    || index.iter().enumerate().any(|(i,row)| !row.encoded || row.capture_source != Some(source)
                        || row.admission_epoch != epoch || row.frame_id.is_none_or(|id| id.monitor != summary.monitor)
                        || row.segment != Some(summary.segment) || row.frame_in_segment != Some(i as u64)) {
                    return Err(invalid());
                }
            }
            #[cfg(test)]
            {
            let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            if registry.closed || version != registry.frames_version
                || registry.frames.is_some_and(|prior| prior.rows > prefix.rows || prior.bytes > prefix.bytes) { return Err(invalid()); }
            registry.frames = Some(prefix);
            drop(registry);
            }
            if let Some(mp4) = self.0.mp4_updates.get() {
                mp4.send(BundleUpdate::Prefix { version, prefix });
                for (_, index) in segments {
                    let mut previous = None;
                    for row in index.iter().filter(|row| row.withdrawn_for_repair) {
                        let id = row.frame_id.ok_or_else(invalid)?;
                        if previous == Some(id) { continue; }
                        previous = Some(id);
                        mp4.send(BundleUpdate::PublishedWithdrawal { id, captured: row.source_t_us.ok_or_else(invalid)?, through: prefix.rows });
                    }
                }
            }
            self.wake();
            Ok(())
        })();
        written.map_err(|error| self.failure(error))
    }
    #[cfg(all(test, feature = "dev-log"))]
    pub(in crate::platform::windows) fn fixture_video_reader(&self)
        -> impl FnMut(MonitorId, SegmentId) -> io::Result<(u64, Rows)> + '_ {
        self.0.worker.bind_correction_input(super::super::controller::CorrectionOwner::Video);
        let (send, mut input) = super::super::pipeline::channel::channel(Default::default());
        assert!(self.0.mp4_updates.set(send).is_ok());
        let (direct, mut withdrawals) = super::super::pipeline::channel::channel(Default::default());
        assert!(self.0.mp4_withdrawals.set(direct).is_ok());
        let mut progress = Progress::default();
        move |monitor, segment| {
            while let Ok(update) = withdrawals.try_recv() { progress.receive_withdrawal(update.id, update.captured); }
            while let Ok(update) = input.try_recv() { progress.receive(update); }
            self.fixture_segment_rows(&progress, monitor, segment)
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_segment_rows(&self, progress: &Progress, monitor: MonitorId, segment: SegmentId) -> io::Result<(u64, Rows)> {
        let (version, prefix) = progress.prefix.ok_or_else(invalid)?;
        let mut scan = Scan::default();
        let mut reader = None;
        let snapshot = self.snapshot(false)?;
        while let Some(candidate) = scan.next(&snapshot, &progress.inventory, version, prefix, prefix.rows, |_| false, &mut reader)? {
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
fn process_one(numbers: &mut BTreeMap<MonitorId, u32>, owner: &Handle, snapshot: &Snapshot, original: &SegmentSummary,
    pictures: repair::CurrentPictures, domain: Domain, ordered: &crate::package::revocation::journal::Ordered, mut issued: Withdrawals) -> io::Result<Option<(Withdrawals, Installation)>> {
    let stage = owner.0.root.join("video-stage");
    fs::create_dir(&stage)?;
    let monitor = original.monitor;
    let repaired = repair::stage_current_segment(owner.root(), &stage, pictures, original, domain,
        |requests| crate::package::revocation::history::PermissionBatch::for_live_requests(domain, ordered, requests, &|| snapshot.check()),
        &snapshot.worker, |id, captured| super::images::withdraw(owner, Some(snapshot.clock), id, captured), &mut issued)?;
    let Some(mut replacements) = repaired.segments else {
        fs::remove_dir_all(&stage)?;
        return Ok(None);
    };
    let mut mapping = repaired.mapping;
    let mut installed = Vec::new();
    let mut ids = std::collections::BTreeMap::new();
    let obsolete = original.segment;
    for segment in &mut replacements {
        let local = segment.segment;
        let canonical = next_replacement_segment(numbers, monitor)?;
        ids.insert(local, canonical);
        installed.push((local, canonical));
        segment.segment = canonical;
    }
    replacements.sort_by_key(|item| item.segment);
    for part in mapping.iter_mut().filter_map(|(_, part)| part.as_mut()) {
        part.segment = *ids.get(&part.segment).ok_or_else(invalid)?;
    }
    let (reply, result) = super::super::pipeline::channel::channel_with_capacity(owner.0.wake.clone(), 1);
    let (wake_owner, observe_owner) = super::super::pipeline::channel::channel_with_capacity(owner.0.wake.clone(), 1);
    let (wake_frames, observe_frames) = super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    owner.0.worker.watch_installation_suspend([wake_owner, wake_frames]);
    let deadline = snapshot.worker.media_repair_deadline();
    let mut budget = InstallationBudget { suspend: observe_owner, deadline };
    budget.check()?;
    let installation = Installation { result, budget };
    let job = Prepared {
        reply, budget: InstallationBudget { suspend: observe_frames, deadline }, owner: owner.clone(), stage, monitor, obsolete, installed, mapping,
        replacements,
    };
    owner.submit(job)?;
    Ok(Some((issued, installation)))
}

/// A single verified job carries the exact old row identities and all replacement media.
pub(in crate::platform::windows) struct Prepared {
    budget: InstallationBudget,
    reply: super::super::pipeline::channel::Sender<BundleUpdate>,
    owner: Handle,
    monitor: MonitorId,
    stage: PathBuf,
    obsolete: SegmentId,
    installed: Vec<(SegmentId, SegmentId)>,
    mapping: Vec<(u64, Option<MediaFragment>)>,
    replacements: Vec<SegmentSummary>,
}

impl Prepared {
    pub(in crate::platform::windows) fn apply(self, file: crate::package::journal::JournalFile,
        video: &mut [MonitorVideo]) -> io::Result<(crate::package::journal::JournalFile, ReadablePrefix)> {
        let owner = &self.owner;
        let budget = std::cell::RefCell::new(self.budget);
        let check = || {
            budget.borrow_mut().check()?;
            owner.check()
        };
        check()?;
        let monitor = self.monitor;
        let lane = video.iter().position(|item| item.monitor == monitor).ok_or_else(invalid)?;
        let obsolete = video[lane].segments.binary_search_by_key(&self.obsolete, |item| item.segment)
            .map_err(|_| invalid())?;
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
        let summary = &mut video[lane];
        let original = summary.segments.remove(obsolete);
        summary.segments.extend(self.replacements.iter().cloned());
        summary.segments.sort_by_key(|item| item.segment);
        summary.repaired_samples = Some(summary.encoded);
        let prefix = corrected.readable_prefix().map_err(io::Error::other)?;
        check()?;
        fs::remove_file(repair::segment_input(owner.root(), &original))?;
        fs::remove_dir_all(&self.stage)?;
        let version = corrected.rewrite_version();
        #[cfg(test)]
        {
            let mut state = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            state.frames = Some(prefix);
            state.frames_version = version;
        }
        self.reply.send(BundleUpdate::Installed { monitor, obsolete: self.obsolete, replacements: self.replacements, version, prefix });
        Ok((corrected, prefix))
    }
}

#[cfg(test)]
#[test]
fn installation_keeps_the_earlier_limit_on_both_sides_of_handoff() {
    use super::super::pipeline::channel::channel_with_capacity;
    let expired = Instant::now();
    let later = expired + std::time::Duration::from_secs(30);
    for (inherited, notified) in [(Some(expired), later), (Some(later), expired), (None, expired)] {
        let (owner, owner_events) = channel_with_capacity(Default::default(), 1);
        let (frames, frames_events) = channel_with_capacity(Default::default(), 1);
        owner.send(notified);
        frames.send(notified);
        for suspend in [owner_events, frames_events] {
            let mut budget = InstallationBudget { suspend, deadline: inherited };
            assert_eq!(budget.check().unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(budget.deadline, Some(expired));
            // Reading the notification once must not release a late installation.
            assert_eq!(budget.check().unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
    }
}
