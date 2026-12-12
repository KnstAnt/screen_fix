//! The PNG writer checks each new provenance suffix and revisits earlier uses
//! when their permission or readiness changes. No historical dispositions are stored.
use super::*;
use crate::package::revocation::rows::Rows;
use crate::package::revocation::journal::{Ordered, SourceOrder};
use repair::{ImageEvidence, ImageProvenance};

#[derive(Default)]
pub struct Progress {
    epochs: Epochs,
    ingress: Option<crate::platform::windows::pipeline::channel::Receiver<MediaUpdate>>,
    sequence: u64, offset: u64, wait: WaitFor,
    active: Withdrawals,
    received: Withdrawals,
    withdrawal_revision: u64,
    first_pending: Option<(u64, u64)>,
    last_pending_seq: u64,
    #[cfg(any(test, feature = "dev-log"))] pub pending_rows: u64,
    #[cfg(any(test, feature = "dev-log"))] pub evaluated: u64,
    #[cfg(test)] after_occurrence: Option<Box<dyn FnOnce(&Handle) -> io::Result<()> + Send>>,
    #[cfg(test)] before_decision: Option<Box<dyn FnOnce(&Handle) -> io::Result<()> + Send>>,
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

    fn mark_active(&mut self, id: FrameId, captured: SessionTimeUs) {
        if self.active.accept(id, captured) {
            self.withdrawal_revision = self.withdrawal_revision.wrapping_add(1);
        }
    }

    pub(in crate::platform::windows) fn receive_events(&mut self) {
        for _ in 0..crate::platform::windows::pipeline::channel::CAPACITY {
            let Some(update) = self.ingress.as_mut().and_then(|input| input.try_recv().ok()) else { break; };
            match update {
                MediaUpdate::Repair(repair) => self.epochs.receive(repair),
                MediaUpdate::Withdrawal { id, captured } => {
                    // A previously issued rewrite remains due after the active mark ages out.
                    self.received.insert(id, captured);
                    self.mark_active(id, captured);
                }
            }
        }
    }

    pub(in crate::platform::windows) fn expire(&mut self, now: SessionTimeUs) {
        self.active.expire(SessionTimeUs(now.0.saturating_sub(CLEANUP_PERIOD.as_micros() as i64)));
    }
    pub(in crate::platform::windows) fn withdrawal_revision(&self) -> u64 { self.withdrawal_revision }
    pub(in crate::platform::windows) fn withdrawn(&self, id: FrameId) -> bool { self.active.contains(id) }

    pub(in crate::platform::windows::live_repair) fn receive_updates(&mut self) -> (Option<cache::Changes>, Withdrawals) {
        self.receive_events();
        (self.epochs.changes.take(), std::mem::take(&mut self.received))
    }

    pub(in crate::platform::windows) fn finish(mut self) -> Withdrawals {
        self.receive_events();
        self.active.include(self.received);
        self.active
    }

    #[cfg(test)] pub fn sequence(&self) -> u64 { self.sequence }
    pub fn report_operations(&self) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("approval_repair", "action=png_operations ingested={} evaluated={} pending_rows={}",
            self.sequence, self.evaluated, self.pending_rows);
    }
    #[cfg(test)] pub fn fixture_after_occurrence(&mut self, hook: impl FnOnce(&Handle) -> io::Result<()> + Send + 'static) { self.after_occurrence = Some(Box::new(hook)); }
    #[cfg(test)] pub fn fixture_before_decision(&mut self, hook: impl FnOnce(&Handle) -> io::Result<()> + Send + 'static) { self.before_decision = Some(Box::new(hook)); }
}
#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy)]
enum Disposition { Pending(WaitFor), Allowed, Forbidden, Rejected, Ignored }

struct Occurrence {
    start: (u64, u64),
    sequence: u64,
    row: ImageProvenance,
    withdrawn: bool,
}
pub fn dirty_pending(progress: &Progress) -> bool {
    progress.ingress.as_ref().is_some_and(|input| !input.is_empty())
        || !progress.received.ranges.is_empty() || progress.epochs.changes.is_some()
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
fn evaluate(snapshot: &Snapshot, rows: &[Occurrence], progress: &Progress, order: &mut PassOrder) -> io::Result<Vec<Disposition>> {
    use crate::package::revocation::history::{Permission, PermissionBatch};
    let mut answers = Vec::with_capacity(rows.len());
    let mut captures = Vec::new();
    for (position, occurrence) in rows.iter().enumerate() {
        snapshot.check()?;
        answers.push(match occurrence.row.evidence {
            ImageEvidence::Elevated { published: true } => Disposition::Allowed,
            ImageEvidence::Elevated { published: false } => Disposition::Ignored,
            ImageEvidence::Ordinary { id, .. } if occurrence.withdrawn || progress.withdrawn(id) => Disposition::Rejected,
            ImageEvidence::Ordinary { admission, bounds, .. } => {
                captures.push((admission, bounds, position));
                Disposition::Allowed
            }
        });
    }
    if captures.is_empty() { return Ok(answers); }
    captures.sort_unstable_by_key(|(admission, _, _)| admission.0);
    let mut requests = Vec::new();
    let current = snapshot.refresh()?;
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
            let span = crate::package::revocation::domains::closed_span(epoch.start, end)?;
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
pub(super) fn correct(owner: &Handle, progress: &mut Progress,
    end: crate::package::journal::ReadablePrefix,
    mut reconcile: impl FnMut(super::RevokedImages) -> io::Result<()>) -> io::Result<ImageCorrection> {
    use super::super::bundles::Impact;
    let committed = end.rows;
    owner.check_snapshot(true)?;
    if end.rows < progress.sequence || end.bytes < progress.offset
        || end.rows == progress.sequence && end.bytes != progress.offset { return Err(invalid()); }
    if committed == 0 {
        let _ = progress.receive_updates();
        return Ok(ImageCorrection::Complete);
    }
    progress.receive_events();
    let snapshot = owner.snapshot_from(true, progress.epochs.readable)?;
    let updates = progress.epochs.changes.take();
    let changes = if let Some(changes) = updates {
        let (batch, remainder) = changes.batch(&snapshot)?;
        progress.epochs.changes = remainder;
        Some(batch)
    } else { None };
    let dispatch = !progress.received.is_empty() || changes.is_some();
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
        let withdrawals = std::mem::take(&mut progress.received);
        let mut order = PassOrder { directory: owner.root().join("png-source"), owned: false, source: None, resolved: None };
        let result = (|| -> io::Result<()> {
            let path = owner.root().join("raw/image_provenance.jsonl");
            let mut rows = Rows::resume_prefix(&path, sequence, offset, end)?;
            let mut last_epoch = None;
            let mut candidates = super::RevokedImages::default();
            let mut selected_rows = Vec::new();
            let mut finish_rows = |rows: &mut Vec<Occurrence>, progress: &mut Progress| -> io::Result<()> {
                let answers = crate::platform::windows::trace_result!(CorrectionEvaluate, [0, 0, committed], {
                    evaluate(&snapshot, rows, progress, &mut order)
                })?;
                for (occurrence, mut state) in rows.drain(..).zip(answers) {
                    if matches!(state, Disposition::Forbidden)
                        && let ImageEvidence::Ordinary { id, bounds, .. } = occurrence.row.evidence
                    {
                        let captured = SessionTimeUs(bounds.earliest.0.midpoint(bounds.latest.0));
                        if progress.withdrawn(id) || withdraw(owner, id, captured)? {
                            progress.mark_active(id, captured);
                            state = Disposition::Rejected;
                        }
                    }
                    #[cfg(test)]
                    if retry && occurrence.sequence == progress.last_pending_seq {
                        if let ImageEvidence::Ordinary { admission, bounds, .. } = occurrence.row.evidence {
                            eprintln!("PNG retry seq={} epoch={} registered={} latest={} fence={} evidence_revision={} decision={state:?}",
                                occurrence.sequence, admission.0, progress.epochs.get(admission).is_some(),
                                bounds.latest.0, snapshot.fence.0, snapshot.prefix.revision());
                        }
                    }
                    if let Disposition::Pending(wait) = state {
                        waiting.merge(wait);
                        last_pending_seq = last_pending_seq.max(occurrence.sequence);
                        if first_pending.is_none_or(|prior| occurrence.start.0 < prior.0) { first_pending = Some(occurrence.start); }
                    }
                    if matches!(state, Disposition::Rejected)
                        && let ImageEvidence::Ordinary { id, .. } = occurrence.row.evidence
                    {
                        candidates.files.insert(occurrence.row.file);
                        candidates.frames.insert(id);
                        if candidates.frames.len() == crate::package::revocation::journal::CHUNK_RECORDS {
                            reconcile(std::mem::take(&mut candidates))?;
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
                if let ImageEvidence::Ordinary { id, admission, bounds } = row.evidence {
                    already_withdrawn = withdrawals.contains(id);
                    selected |= already_withdrawn;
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
            if !candidates.frames.is_empty() {
                reconcile(candidates)?;
            }
            Ok(())
        })();
        let cleanup = order.clear();
        if let Err(error) = result {
            progress.received.include(withdrawals);
            return Err(error);
        }
        cleanup?;
    }
    progress.sequence = end.rows;
    progress.offset = end.bytes;
    progress.wait = waiting;
    progress.first_pending = first_pending;
    progress.last_pending_seq = last_pending_seq;
    if dirty_pending(progress) {
        owner.0.worker.pipeline_notify().correction_changed();
    }
    Ok(if waiting.pending() { ImageCorrection::Pending(waiting) } else { ImageCorrection::Complete })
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
    sender.send(MediaUpdate::Repair(RepairUpdate::Epoch(entry(1, None, 1))));
    sender.send(MediaUpdate::Repair(RepairUpdate::Epoch(entry(1, Some(SessionTimeUs(2)), 2))));
    for id in 2..=channel::CAPACITY as u64 {
        sender.send(MediaUpdate::Repair(RepairUpdate::Epoch(entry(id, None, id + 1))));
    }
    assert!(progress.receive_updates().0.is_some());
    assert_eq!(progress.epochs.entries[&AdmissionEpoch(1)].value.end, Some(SessionTimeUs(2)));
    assert_eq!(progress.epochs.entries.len(), channel::CAPACITY);
    assert!(progress.receive_updates().0.is_none());
}


#[cfg(test)]
#[test]
fn png_marks_age_by_capture_time_without_cancelling_accepted_rewrites() {
    use crate::platform::windows::pipeline::channel;
    use crate::protocol::{CaptureEpoch, FrameSequence, MonitorId};

    let (sender, receiver) = channel::channel(Default::default());
    let mut progress = Progress { ingress: Some(receiver), ..Default::default() };
    let frame = |seq| FrameId { monitor: MonitorId(1), epoch: CaptureEpoch(1), sequence: FrameSequence(seq) };
    for (seq, captured) in [(1, 49), (2, 50)] {
        sender.send(MediaUpdate::Withdrawal { id: frame(seq), captured: SessionTimeUs(captured) });
    }
    progress.receive_events();
    progress.expire(SessionTimeUs(60_000_050));
    assert!(!progress.withdrawn(frame(1)));
    assert!(progress.withdrawn(frame(2)));
    sender.send(MediaUpdate::Withdrawal { id: frame(3), captured: SessionTimeUs(49) });
    let (_, issued) = progress.receive_updates();
    assert!(!progress.withdrawn(frame(3)));
    assert_eq!(progress.withdrawal_revision(), 2);
    // Source-issued corrections remain due for published uses across the local sweep.
    for seq in 1..=3 { assert!(issued.contains(frame(seq))); }
}
