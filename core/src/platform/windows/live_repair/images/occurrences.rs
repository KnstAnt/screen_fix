//! The PNG writer checks each new provenance suffix and revisits earlier uses
//! when their permission or readiness changes. No historical dispositions are stored.
use super::*;
use crate::package::revocation::rows::Rows;
use crate::package::revocation::journal::{Ordered, SourceOrder};
use repair::{ImageEvidence, ImageProvenance};

#[derive(Default)]
pub struct Progress {
    epochs: Epochs,
    ingress: Option<crate::platform::windows::pipeline::channel::Receiver<RepairUpdate>>,
    sequence: u64, offset: u64, capture: u64, wait: WaitFor,
    first_pending: Option<(u64, u64)>,
    last_pending_seq: u64,
    #[cfg(any(test, feature = "dev-log"))] pub pending_rows: u64,
    #[cfg(any(test, feature = "dev-log"))] pub evaluated: u64,
    #[cfg(any(test, feature = "dev-log"))] pub digest_rows: u64,
    #[cfg(test)] after_occurrence: Option<Box<dyn FnOnce(&Handle) -> io::Result<()> + Send>>,
    #[cfg(test)] before_decision: Option<Box<dyn FnOnce(&Handle) -> io::Result<()> + Send>>,
    #[cfg(test)] after_delete: Option<Box<dyn FnOnce(&Handle) + Send>>,
}
impl Progress {
    pub(in crate::platform::windows) fn connect(&mut self, live: &Handle, wake: Arc<crate::platform::windows::pipeline::Wake>) -> io::Result<()> {
        let (sender, receiver) = crate::platform::windows::pipeline::channel::channel(wake);
        live.0.png_updates.set(sender).map_err(|_| invalid())?;
        self.ingress = Some(receiver);
        // Some isolated fixtures attach their PNG owner after simulating start.
        #[cfg(test)]
        self.epochs.entries.extend(live.0.registration.lock().unwrap().fixture_epochs.entries.iter().map(|(key, value)| (*key, *value)));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fixture_connect(&mut self, live: &Handle) {
        if self.ingress.is_none() { self.connect(live, Default::default()).unwrap(); }
    }

    pub(in crate::platform::windows::live_repair) fn receive_updates(&mut self) -> Option<cache::Changes> {
        let receiver = self.ingress.as_mut()?;
        for _ in 0..crate::platform::windows::pipeline::channel::CAPACITY {
            let Ok(update) = receiver.try_recv() else { break; };
            self.epochs.receive(update);
        }
        self.epochs.changes.take()
    }

    #[cfg(test)] pub fn sequence(&self) -> u64 { self.sequence }
    pub fn report_operations(&self) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("approval_repair", "action=png_operations ingested={} evaluated={} pending_rows={} digest_rows={}",
            self.sequence, self.evaluated, self.pending_rows, self.digest_rows);
    }
    #[cfg(test)] pub fn fixture_after_occurrence(&mut self, hook: impl FnOnce(&Handle) -> io::Result<()> + Send + 'static) { self.after_occurrence = Some(Box::new(hook)); }
    #[cfg(test)] pub fn fixture_after_delete(&mut self, hook: impl FnOnce(&Handle) + Send + 'static) { self.after_delete = Some(Box::new(hook)); }
    #[cfg(test)] pub fn fixture_before_decision(&mut self, hook: impl FnOnce(&Handle) -> io::Result<()> + Send + 'static) { self.before_decision = Some(Box::new(hook)); }
}
#[derive(Clone, Copy)]
enum Disposition { Pending(WaitFor), Allowed, Forbidden, Rejected, Ignored }

struct Occurrence {
    start: (u64, u64),
    sequence: u64,
    row: ImageProvenance,
    withdrawn: bool,
}
pub fn dirty_pending(owner: &Handle, progress: &Progress) -> bool {
    progress.ingress.as_ref().is_some_and(|input| !input.is_empty())
        || owner.capture_revision() != progress.capture
        || progress.epochs.changes.is_some()
}
// The PNG writer owns these two sort views only for its current provenance pass.
struct PassOrder {
    directory: PathBuf,
    owned: bool,
    source: Option<SourceOrder>,
    resolved: Option<(u64, Ordered)>,
}
impl PassOrder {
    fn ordered(&mut self, snapshot: &Snapshot, epoch: u64) -> io::Result<&Ordered> {
        let check = || snapshot.check();
        if self.source.as_ref().is_none_or(|source| source.revision() != snapshot.prefix.revision()) {
            self.clear()?;
            fs::create_dir(&self.directory)?;
            self.owned = true;
            self.source = Some(snapshot.prefix.source_for_operation(snapshot.clock, &self.directory, &check)?);
        }
        let source = self.source.as_ref().ok_or_else(invalid)?;
        if self.resolved.as_ref().is_none_or(|(current, _)| *current != epoch) {
            let directory = self.directory.join("resolved");
            if self.resolved.take().is_some() && source.revision() != 0 { fs::remove_dir_all(&directory)?; }
            self.resolved = Some((epoch, source.resolve_for_operation(epoch, &directory, &check)?));
        }
        Ok(&self.resolved.as_ref().ok_or_else(invalid)?.1)
    }
    fn clear(&mut self) -> io::Result<()> {
        self.resolved = None;
        self.source = None;
        if self.owned {
            fs::remove_dir_all(&self.directory)?;
            self.owned = false;
        }
        Ok(())
    }
}
fn evaluate(owner: &Handle, snapshot: &Snapshot, rows: &[Occurrence], progress: &Progress, order: &mut PassOrder) -> io::Result<Vec<Disposition>> {
    use crate::package::revocation::history::{Permission, PermissionBatch};
    let mut answers = Vec::with_capacity(rows.len());
    let mut captures = Vec::new();
    for (position, occurrence) in rows.iter().enumerate() {
        snapshot.check()?;
        answers.push(match occurrence.row.evidence {
            ImageEvidence::Elevated { published: true } => Disposition::Allowed,
            ImageEvidence::Elevated { published: false } => Disposition::Ignored,
            ImageEvidence::Ordinary { id, .. } if occurrence.withdrawn || owner.image_withdrawn(id) => Disposition::Rejected,
            ImageEvidence::Ordinary { admission, bounds, .. } => {
                captures.push((admission, bounds, position));
                Disposition::Allowed
            }
        });
    }
    if captures.is_empty() { return Ok(answers); }
    captures.sort_unstable_by_key(|(admission, _, _)| admission.0);
    let mut requests = Vec::new();
    let current = owner.snapshot(true)?;
    for group in captures.chunk_by(|a, b| a.0 == b.0) {
        let admission = group[0].0;
        let Some(epoch) = progress.epochs.get(admission)
        else {
            for &(_, _, position) in group { answers[position] = Disposition::Pending(WaitFor::epoch()); }
            continue;
        };
        for &(_, bounds, position) in group {
            let wait = WaitFor::capture(bounds.latest, snapshot.fence, epoch.end)?;
            if wait.pending() {
                answers[position] = Disposition::Pending(wait);
                continue;
            }
            let end = epoch.end.unwrap_or(snapshot.fence).min(snapshot.fence).min(current.fence);
            let span = Span::new(epoch.start, end).ok_or_else(invalid)?;
            let domain = Domain { epoch: epoch.epoch.0, source: epoch.source, span };
            requests.push((domain, Permission::Capture(bounds), position));
        }
    }
    drop(captures);
    if requests.is_empty() { return Ok(answers); }
    for group in requests.chunk_by(|a, b| a.0.epoch == b.0.epoch) {
        let domain = group[0].0;
        let ordered = order.ordered(&current, domain.epoch)?;
        let seeds = group.iter().map(|&(_, request, _)| request).collect();
        let batch = PermissionBatch::for_live_requests(domain, ordered, seeds, &|| current.check())?;
        for &(_, request, position) in group {
            current.check()?;
            answers[position] = if batch.permits(domain.epoch, SelectedSourceKind::Ordinary, request)? {
                Disposition::Allowed
            } else { Disposition::Forbidden };
        }
    }
    current.check()?;
    Ok(answers)
}
pub(super) fn correct(owner: &Handle, images: &mut Vec<ImageFile>, progress: &mut Progress,
    end: crate::package::journal::ReadablePrefix,
    mut reconcile: impl FnMut(std::collections::BTreeSet<String>) -> io::Result<std::collections::BTreeSet<String>>) -> io::Result<ImageCorrection> {
    use super::super::bundles::Impact;
    let committed = end.rows;
    owner.check_snapshot(true)?;
    if end.rows < progress.sequence || end.bytes < progress.offset
        || end.rows == progress.sequence && end.bytes != progress.offset { return Err(invalid()); }
    if committed == 0 {
        let _ = progress.receive_updates();
        progress.capture = owner.capture_revision();
        return Ok(ImageCorrection::Complete);
    }
    let updates = progress.receive_updates();
    let snapshot = owner.snapshot(true)?;
    let capture = owner.capture_revision();
    let changes = if let Some(changes) = updates {
        let (batch, remainder) = changes.batch(&snapshot)?;
        progress.epochs.changes = remainder;
        Some(batch)
    } else { None };
    let withdrawals = capture != progress.capture;
    let dispatch = withdrawals || changes.is_some();
    let retry = progress.wait.pending() && (dispatch || progress.wait.reached(Some(snapshot.fence)));
    // Revisit the unresolved range and then resume at the first unread row.
    let pending = progress.first_pending;
    let (mut sequence, mut offset) = if dispatch { (0, 0) }
        else if retry { pending.ok_or_else(invalid)? }
        else { (progress.sequence, progress.offset) };
    let mut waiting = if retry { WaitFor::default() } else { progress.wait };
    let mut first_pending = if retry { None } else { pending };
    let mut last_pending_seq = if retry { 0 } else { progress.last_pending_seq };
    if sequence < end.rows {
        let mut order = PassOrder { directory: owner.root().join("png-source"), owned: false, source: None, resolved: None };
        let result = (|| -> io::Result<()> {
            let path = owner.root().join("raw/image_provenance.jsonl");
            let mut rows = Rows::resume_prefix(&path, sequence, offset, end)?;
            let mut last_epoch = None;
            let mut candidates = std::collections::BTreeMap::new();
            let mut selected_rows = Vec::new();
            let mut finish_rows = |rows: &mut Vec<Occurrence>, progress: &mut Progress| -> io::Result<()> {
                let answers = crate::platform::windows::trace_result!(CorrectionEvaluate, [0, 0, committed], {
                    evaluate(owner, &snapshot, rows, progress, &mut order)
                })?;
                for (occurrence, mut state) in rows.drain(..).zip(answers) {
                    if let ImageEvidence::Ordinary { id, bounds, .. } = occurrence.row.evidence {
                        if occurrence.withdrawn || owner.image_withdrawn(id) { state = Disposition::Rejected; }
                        else if matches!(state, Disposition::Forbidden)
                            && withdraw(owner, id, SessionTimeUs(bounds.earliest.0.midpoint(bounds.latest.0)))? {
                            state = Disposition::Rejected;
                        }
                    }
                    if let Disposition::Pending(wait) = state {
                        waiting.merge(wait);
                        last_pending_seq = last_pending_seq.max(occurrence.sequence);
                        if first_pending.is_none_or(|prior| occurrence.start.0 < prior.0) { first_pending = Some(occurrence.start); }
                    }
                    if matches!(state, Disposition::Rejected | Disposition::Ignored) {
                        candidates.entry(occurrence.row.file).or_insert(None);
                        if candidates.len() == crate::package::revocation::journal::CHUNK_RECORDS {
                            reduce(owner, &snapshot, images, progress, end, &mut candidates, &mut reconcile)?;
                        }
                    }
                }
                Ok(())
            };
            loop {
                if retry && !dispatch && sequence == progress.last_pending_seq && sequence < progress.sequence {
                    sequence = progress.sequence;
                    offset = progress.offset;
                    if sequence == end.rows { break; }
                    rows = Rows::resume_prefix(&path, sequence, offset, end)?;
                }
                let Some(value) = rows.next(&|| snapshot.check())? else { break; };
                let start = (sequence, offset);
                sequence = value["seq"].as_u64().ok_or_else(invalid)?;
                offset = offset.checked_add(rows.last_size()).ok_or_else(invalid)?;
                let row = ImageProvenance::parse(&value)?;
                let fresh = sequence > progress.sequence;
                let recheck_pending = retry && pending.is_some_and(|(before, _)| sequence > before && sequence <= progress.last_pending_seq);
                let mut selected = fresh || recheck_pending;
                let mut already_withdrawn = false;
                if !selected && let ImageEvidence::Ordinary { id, admission, bounds } = row.evidence {
                    already_withdrawn = withdrawals && owner.image_withdrawn(id);
                    selected = already_withdrawn;
                    if !selected && let Some(range) = &changes {
                        if last_epoch.is_none_or(|(epoch, _)| epoch != admission.0) {
                            last_epoch = Some((admission.0, range.impact(admission.0, progress.epochs.entries.get(&admission))));
                        }
                        selected |= match last_epoch {
                            Some((_, Impact::From(at))) => at <= bounds.latest,
                            _ => false,
                        };
                    }
                }
                if !selected { continue; }
                #[cfg(test)]
                if fresh && let Some(hook) = progress.after_occurrence.take() { hook(owner)?; }
                #[cfg(test)]
                if let Some(hook) = progress.before_decision.take() { hook(owner)?; }
                #[cfg(any(test, feature = "dev-log"))] {
                    progress.evaluated = progress.evaluated.saturating_add(1);
                    if recheck_pending { progress.pending_rows = progress.pending_rows.saturating_add(1); }
                }
                selected_rows.push(Occurrence { start, sequence, row, withdrawn: already_withdrawn });
                if selected_rows.len() == crate::package::revocation::journal::CHUNK_RECORDS {
                    finish_rows(&mut selected_rows, progress)?;
                }
            }
            if !selected_rows.is_empty() { finish_rows(&mut selected_rows, progress)?; }
            if !candidates.is_empty() {
                reduce(owner, &snapshot, images, progress, end, &mut candidates, &mut reconcile)?;
            }
            Ok(())
        })();
        let cleanup = order.clear();
        result?;
        cleanup?;
    }
    progress.sequence = end.rows;
    progress.offset = end.bytes;
    progress.wait = waiting;
    progress.first_pending = first_pending;
    progress.last_pending_seq = last_pending_seq;
    progress.capture = capture;
    if dirty_pending(owner, progress) {
        owner.0.worker.pipeline_notify().correction_changed();
    }
    Ok(if waiting.pending() { ImageCorrection::Pending(waiting) } else { ImageCorrection::Complete })
}

// The PNG writer owns the whole operation between saves. Even when the outer
// occurrence cursor has not reached a later use, this scan includes it. A
// not-yet-decided ordinary use protects the digest until its own withdrawal.
fn reduce(owner: &Handle, snapshot: &Snapshot, images: &mut Vec<ImageFile>, progress: &mut Progress,
    end: crate::package::journal::ReadablePrefix, batch: &mut std::collections::BTreeMap<String, Option<(bool, bool)>>,
    reconcile: &mut impl FnMut(std::collections::BTreeSet<String>) -> io::Result<std::collections::BTreeSet<String>>) -> io::Result<()> {
    #[cfg(feature = "dev-log")]
    let _digest = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::CorrectionDigest, [0, 0, end.rows]);
    let mut rows = Rows::prefix(&owner.root().join("raw/image_provenance.jsonl"), end.rows, end.bytes)?;
    while let Some(value) = rows.next(&|| snapshot.check())? {
        #[cfg(any(test, feature = "dev-log"))] { progress.digest_rows = progress.digest_rows.saturating_add(1); }
        let row = ImageProvenance::parse(&value)?;
        let Some(claims) = batch.get_mut(&row.file) else { continue; };
        let (protected, rejected) = claims.get_or_insert((false, false));
        // A surviving use keeps this file for this pass. Reconciliation below
        // still checks individual Stills references for every targeted file.
        if *protected { continue; }
        match row.evidence {
            ImageEvidence::Ordinary { id, .. } if owner.image_withdrawn(id) => *rejected = true,
            ImageEvidence::Ordinary { .. } | ImageEvidence::Elevated { published: true } => *protected = true,
            ImageEvidence::Elevated { published: false } => {},
        }
    }
    if batch.values().any(Option::is_none) { return Err(invalid()); }
    let references = reconcile(batch.keys().cloned().collect())?;
    let mut removed = std::collections::BTreeSet::new();
    let result = (|| {
        for (file, claims) in std::mem::take(batch) {
            snapshot.check()?;
            if claims != Some((false, true)) || references.contains(&file) { continue; }
            let path = owner.root().join(&file);
            let pending = path.with_extension("png.pending");
            repair::remove_file_if_present(&path)?;
            // Reflect an unlink (or confirmed absence) even when Stop or an IO
            // failure intervenes before deleting the pending counterpart.
            removed.insert(file);
            #[cfg(test)]
            if let Some(hook) = progress.after_delete.take() { hook(owner); }
            snapshot.check()?;
            repair::remove_file_if_present(&pending)?;
        }
        Ok(())
    })();
    if !removed.is_empty() {
        #[cfg(feature = "dev-log")]
        let _cleanup = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::CorrectionCleanup, [0, 0, end.rows]);
        images.retain(|image| !removed.contains(&image.file));
    }
    result
}

#[cfg(test)]
#[test]
fn png_epoch_fifo_keeps_the_close_when_the_opening_is_evicted() {
    use crate::platform::windows::pipeline::channel;
    let (sender, receiver) = channel::channel(Default::default());
    let mut progress = Progress { ingress: Some(receiver), ..Default::default() };
    let entry = |id, end, revision| RegisteredEpoch {
        value: Epoch { epoch: AdmissionEpoch(id), source: SelectedSourceKind::Ordinary,
            start: SessionTimeUs(id as i64), end },
        opened: id, updated: revision,
    };
    sender.send(RepairUpdate::Epoch(entry(1, None, 1)));
    sender.send(RepairUpdate::Epoch(entry(1, Some(SessionTimeUs(2)), 2)));
    for id in 2..=channel::CAPACITY as u64 {
        sender.send(RepairUpdate::Epoch(entry(id, None, id + 1)));
    }
    assert!(progress.receive_updates().is_some());
    assert_eq!(progress.epochs.entries[&AdmissionEpoch(1)].value.end, Some(SessionTimeUs(2)));
    assert_eq!(progress.epochs.entries.len(), channel::CAPACITY);
    assert!(progress.receive_updates().is_none());
}
