//! The PNG writer checks each new provenance suffix and revisits earlier uses
//! when their permission or readiness changes. No historical dispositions are stored.
use super::*;
use crate::package::revocation::rows::{PngReader, Rows};
use crate::package::revocation::journal::{Ordered, SourceOrder};
use repair::{ImageEvidence, ImageProvenance};

#[cfg(feature = "dev-log")]
#[derive(Default, Debug, serde::Serialize)]
struct PassCounts {
    passes: u64,
    full: u64,
    suffix: u64,
    retry: u64,
    withdrawal: u64,
    epoch_change: u64,
    empty_prefix: u64,
    no_unread_rows: u64,
    no_candidates: u64,
    previous_revision: Option<u64>,
    revision: Option<u64>,
    start_offset: u64,
    selection_us: u128,
    read_rows: u64,
    read_bytes: u64,
    selected: u64,
    checked: u64,
    provenance_opens: u64,
    evidence_opens: u64,
    prefix_hits: u64,
    prefix_captures: u64,
    prefix_fallbacks: u64,
    prefix_us: u128,
    rejected: u64,
    source_orders: u64,
    resolved_orders: u64,
    source_rows: u64,
    rewrite_requests: u64,
    fallback: crate::package::revocation::history::FallbackCounts,
}

#[derive(Default)]
pub struct Progress {
    pub(in crate::platform::windows) rows: Option<crate::platform::windows::pipeline::channel::Sender<crate::platform::windows::still_rows::Update>>,
    pub(in crate::platform::windows) bans: Option<crate::platform::windows::context::MediaBans>,
    #[cfg(feature = "dev-log")] counts: PassCounts,
    epochs: Epochs,
    provenance: PngReader,
    png_prefix: crate::package::revocation::history::PngPrefix,
    ingress: Option<crate::platform::windows::pipeline::channel::Receiver<RepairUpdate>>,
    withdrawals: Option<crate::platform::windows::pipeline::channel::Receiver<Withdrawal>>,
    sequence: u64, offset: u64, wait: WaitFor,
    // Independent maxima over committed captures, including late arrivals.
    prefix_bounds: Option<(AdmissionEpoch, SessionTimeUs)>,
    // Accepted frame identities survive the sweep and transfer at Stop.
    active: Withdrawals,
    // Only this batch schedules a pass over already published occurrences.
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
        let (direct, withdrawals) = crate::platform::windows::pipeline::channel::channel(wake.clone());
        let (sender, receiver) = crate::platform::windows::pipeline::channel::channel(wake);
        #[cfg(feature = "dev-log")]
        sender.classify(&["Epoch", "History"], |update| match update {
            RepairUpdate::Epoch(_) => 0,
            RepairUpdate::History(..) => 1,
        });
        #[cfg(feature = "dev-log")]
        direct.classify(&["Withdrawal"], |_| 0);
        live.0.png_withdrawals.set(direct).map_err(|_| invalid())?;
        self.withdrawals = Some(withdrawals);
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

    pub(in crate::platform::windows) fn mark_active(&mut self, id: FrameId, captured: SessionTimeUs) {
        if self.active.insert(id, captured) {
            self.withdrawal_revision = self.withdrawal_revision.wrapping_add(1);
        }
    }

    pub(in crate::platform::windows) fn receive_withdrawals(&mut self) {
        for _ in 0..crate::platform::windows::pipeline::channel::CAPACITY {
            let Some(update) = self.withdrawals.as_mut().and_then(|input| input.try_recv().ok()) else { break; };
            // A previously issued rewrite remains due after the active mark ages out.
            self.received.insert(update.id, update.captured);
            self.mark_active(update.id, update.captured);
            if let Some(rows) = &self.rows {
                rows.send(crate::platform::windows::still_rows::Update::Withdrawal(update));
            }
        }
    }

    pub(in crate::platform::windows) fn receive_events(&mut self) {
        if let Some(bans) = &mut self.bans { bans.latest(); }
        self.receive_withdrawals();
        for _ in 0..crate::platform::windows::pipeline::channel::CAPACITY {
            let Some(update) = self.ingress.as_mut().and_then(|input| input.try_recv().ok()) else { break; };
            self.epochs.receive(update);
        }
    }

    pub(in crate::platform::windows) fn has_history_batch(&self) -> bool {
        self.epochs.changes.is_some()
    }

    pub(in crate::platform::windows) fn expire(&mut self, now: SessionTimeUs) {
        let cutoff = SessionTimeUs(now.0.saturating_sub(CLEANUP_PERIOD.as_micros() as i64));
        for (_, captured) in self.active.ranges.values_mut() {
            if captured.is_some_and(|at| at < cutoff) { *captured = None; }
        }
    }
    pub(in crate::platform::windows) fn withdrawal_revision(&self) -> u64 { self.withdrawal_revision }
    pub(in crate::platform::windows) fn withdrawn(&self, id: FrameId) -> bool { self.active.contains(id) }

    pub(in crate::platform::windows::live_repair) fn receive_updates(&mut self) -> (Option<cache::Changes>, Withdrawals) {
        self.receive_events();
        (self.epochs.changes.take(), std::mem::take(&mut self.received))
    }

    pub(in crate::platform::windows) fn finish(mut self) -> Withdrawals {
        self.receive_events();
        // Each received withdrawal was marked before forwarding to Stills.
        // A consumed, empty or interrupted pass cannot change that identity.
        self.active
    }

    #[cfg(test)] pub fn sequence(&self) -> u64 { self.sequence }
    #[cfg(all(test, feature = "dev-log"))]
    pub fn report_operations(&self) {
        crate::devlog::batch(|batch| self.report_into(batch));
    }

    #[cfg(feature = "dev-log")]
    pub fn report_into(&self, batch: &mut crate::devlog::Batch) {
        if let Some(input) = &self.withdrawals {
            crate::devlog::devlog!(batch; "fifo", "png_withdrawals={:?}", input.counts());
            for op in input.operation_counts() { crate::devlog::devlog!(batch; "fifo", "png_withdrawals={op:?}"); }
        }
        if let Some(input) = &self.ingress {
            crate::devlog::devlog!(batch; "fifo", "png_updates={:?}", input.counts());
            for op in input.operation_counts() { crate::devlog::devlog!(batch; "fifo", "png_updates={op:?}"); }
        }
        crate::devlog::devlog!(batch; "approval_repair", "action=png_operations ingested={} evaluated={} pending_rows={}",
            self.sequence, self.evaluated, self.pending_rows);
        crate::devlog::devlog!(batch; "approval_repair", "action=png_passes {:?}", self.counts);
        #[cfg(all(test, feature = "dev-log"))]
        crate::platform::windows::video_diagnostics::fixture_correction(&self.counts);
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
    state: Disposition,
}
pub fn dirty_pending(progress: &Progress) -> bool {
    progress.ingress.as_ref().is_some_and(|input| !input.is_empty())
        || progress.withdrawals.as_ref().is_some_and(|input| !input.is_empty())
        || !progress.received.is_empty() || progress.has_history_batch()
}
// The PNG writer owns these two sort views only for its current provenance pass.
struct PassOrder {
    directory: PathBuf,
    owned: bool,
    source: Option<SourceOrder>,
    resolved: Option<(u64, Ordered)>,
    #[cfg(feature = "dev-log")] sources: u64,
    #[cfg(feature = "dev-log")] resolutions: u64,
    #[cfg(feature = "dev-log")] checked: u64,
    #[cfg(feature = "dev-log")] prefix_hits: u64,
    #[cfg(feature = "dev-log")] prefix_captures: u64,
    #[cfg(feature = "dev-log")] prefix_fallbacks: u64,
    #[cfg(feature = "dev-log")] prefix_us: u128,
    #[cfg(feature = "dev-log")] source_rows: u64,
}
impl PassOrder {
    fn ordered(&mut self, snapshot: &Snapshot, epoch: u64) -> io::Result<&Ordered> {
        let check = || snapshot.check();
        if self.source.as_ref().is_none_or(|source| source.revision() != snapshot.prefix.revision()) {
            self.clear()?;
            fs::create_dir(&self.directory)?;
            self.owned = true;
            self.source = Some(crate::platform::windows::trace_result!(CorrectionSource, [0, epoch, snapshot.prefix.revision()], {
                snapshot.prefix.source_for_operation(snapshot.clock, &self.directory, &check)
            })?);
            #[cfg(feature = "dev-log")]
            { self.sources += 1; self.source_rows += snapshot.prefix.revision(); }
        }
        let source = self.source.as_ref().ok_or_else(invalid)?;
        if self.resolved.as_ref().is_none_or(|(current, _)| *current != epoch) {
            let directory = self.directory.join("resolved");
            if self.resolved.take().is_some() && source.revision() != 0 { fs::remove_dir_all(&directory)?; }
            self.resolved = Some((epoch, crate::platform::windows::trace_result!(CorrectionResolve, [0, epoch, source.revision()], {
                source.resolve_for_operation(epoch, &directory, &check)
            })?));
            #[cfg(feature = "dev-log")]
            { self.resolutions += 1; }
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
fn evaluate(snapshot: &Snapshot, rows: &mut [Occurrence], progress: &mut Progress, order: &mut PassOrder) -> io::Result<()> {
    use crate::package::revocation::history::{Permission, PermissionBatch};
    let mut captures = Vec::new();
    for (position, occurrence) in rows.iter_mut().enumerate() {
        snapshot.check()?;
        occurrence.state = match occurrence.row.evidence {
            ImageEvidence::LegacyElevated { published: true } => Disposition::Allowed,
            ImageEvidence::LegacyElevated { published: false } => Disposition::Ignored,
            ImageEvidence::Capture { id, .. } if matches!(occurrence.state, Disposition::Rejected) || progress.withdrawn(id) => Disposition::Rejected,
            ImageEvidence::Capture { admission, bounds, .. } => {
                captures.push((admission, bounds, position));
                Disposition::Allowed
            }
        };
    }
    if captures.is_empty() { return Ok(()); }
    captures.sort_unstable_by_key(|(admission, _, _)| admission.0);
    let mut requests = Vec::new();
    let current = snapshot.refresh()?;
    for group in captures.chunk_by(|a, b| a.0 == b.0) {
        let admission = group[0].0;
        let Some(epoch) = progress.epochs.get(admission)
        else {
            for &(_, _, position) in group { rows[position].state = Disposition::Pending(WaitFor::epoch()); }
            continue;
        };
        // The admission and both snapshot fences are fixed for this group.
        // Leave an entirely pending group untouched, including error ordering.
        let mut ready_domain = None;
        for &(_, bounds, position) in group {
            let wait = WaitFor::capture(bounds.latest, snapshot.fence, epoch.end)?;
            if wait.pending() {
                rows[position].state = Disposition::Pending(wait);
                continue;
            }
            let domain = if let Some(domain) = ready_domain { domain } else {
                let end = epoch.end.unwrap_or(snapshot.fence).min(snapshot.fence).min(current.fence);
                let span = crate::package::revocation::domains::closed_span(epoch.start, end)?;
                let domain = Domain { epoch: epoch.epoch.0, source: epoch.source, span };
                ready_domain = Some(domain);
                domain
            };
            requests.push((domain, Permission::Capture(bounds), position));
        }
    }
    drop(captures);
    if requests.is_empty() { return Ok(()); }
    for group in requests.chunk_by(|a, b| a.0.epoch == b.0.epoch) {
        let domain = group[0].0;
        let mut seeds: Vec<_> = group.iter().map(|&(_, request, _)| request).collect();
        // Use the refreshed evidence, even when the pass began on an older
        // notification. Both paths use the same domain and per-row checks.
        #[cfg(feature = "dev-log")]
        let started = Instant::now();
        let fast = progress.png_prefix.batch(current.clock, &current.prefix, domain, &mut seeds, &|| current.check())?;
        #[cfg(feature = "dev-log")]
        {
            order.prefix_us += started.elapsed().as_micros();
            order.prefix_hits += u64::from(fast.is_some());
            let covered = (group.len() - seeds.len()) as u64;
            order.prefix_captures += covered;
            if !seeds.is_empty() {
                order.prefix_fallbacks += 1;
                progress.png_prefix.describe_fallback(domain, &seeds, covered, &mut progress.counts.fallback);
            }
        }
        let ordered = if seeds.is_empty() { None } else { Some(order.ordered(&current, domain.epoch)?) };
        #[cfg(feature = "dev-log")]
        let _permission = crate::platform::windows::video_diagnostics::owner_span(
            crate::platform::windows::video_diagnostics::Stage::CorrectionPermission, [0, domain.epoch, group.len() as u64]);
        let fallback = ordered.map(|ordered|
            PermissionBatch::for_live_requests(domain, ordered, seeds, &|| current.check())).transpose()?;
        for &(_, request, position) in group {
            current.check()?;
            let ImageEvidence::Capture { source, .. } = rows[position].row.evidence else { return Err(invalid()); };
            let allowed = match &fast {
                Some(batch) if batch.permits(domain.epoch, source, request)? => true,
                _ => fallback.as_ref().ok_or_else(invalid)?.permits(domain.epoch, source, request)?,
            };
            rows[position].state = if allowed { Disposition::Allowed } else { Disposition::Forbidden };
        }
        #[cfg(feature = "dev-log")]
        { order.checked += group.len() as u64; }
    }
    current.check()?;
    Ok(())
}
pub(super) fn correct(owner: &Handle, clock: crate::protocol::ClockOrigin, progress: &mut Progress,
    end: crate::package::journal::ReadablePrefix,
    mut reconcile: impl FnMut(super::RevokedImages) -> io::Result<()>) -> io::Result<ImageCorrection> {
    use super::super::bundles::Impact;
    let committed = end.rows;
    owner.check_snapshot(true, &owner.0.worker)?;
    if end.rows < progress.sequence || end.bytes < progress.offset
        || end.rows == progress.sequence && end.bytes != progress.offset { return Err(invalid()); }
    #[cfg(feature = "dev-log")]
    { progress.counts.passes += 1; }
    if committed == 0 {
        #[cfg(feature = "dev-log")]
        { progress.counts.empty_prefix += 1; }
        let _ = progress.receive_updates();
        return Ok(ImageCorrection::Complete);
    }
    progress.receive_events();
    let snapshot = owner.snapshot_from(true, Some(clock), progress.epochs.readable)?;
    let updates = progress.epochs.changes.take();
    let changes = if let Some(changes) = updates {
        let (batch, remainder) = changes.batch(&snapshot)?;
        progress.epochs.changes = remainder;
        Some(batch)
    } else { None };
    let mut prefix_bounds = progress.prefix_bounds;
    let dispatch = !progress.received.is_empty() || changes.as_ref().is_some_and(|batch| {
        progress.wait.pending() || prefix_bounds.is_some_and(|(epoch, latest)| batch.affects_prefix(epoch, latest))
    });
    let retry = progress.wait.pending() && (dispatch || progress.wait.reached(Some(snapshot.fence)));
    // Revisit the unresolved range and then resume at the first unread row.
    let pending = progress.first_pending;
    let (mut sequence, mut offset) = if dispatch { (0, 0) }
        else if retry { pending.ok_or_else(invalid)? }
        else { (progress.sequence, progress.offset) };
    let mut waiting = if retry { WaitFor::default() } else { progress.wait };
    let mut first_pending = if retry { None } else { pending };
    let mut last_pending_seq = if retry { 0 } else { progress.last_pending_seq };
    #[cfg(feature = "dev-log")]
    let (mut read_rows, mut bytes_read, mut rejected, mut rewrites) = (0_u64, 0_u64, 0_u64, 0_u64);
    #[cfg(feature = "dev-log")]
    let selected_before = progress.evaluated;
    #[cfg(feature = "dev-log")]
    {
        let counts = &mut progress.counts;
        counts.previous_revision = counts.revision;
        counts.revision = Some(snapshot.prefix.revision());
        counts.start_offset = offset;
        counts.retry += u64::from(retry);
        counts.withdrawal += u64::from(!progress.received.is_empty());
        counts.epoch_change += u64::from(changes.is_some());
        counts.suffix += u64::from(!dispatch && !retry && sequence < end.rows);
        counts.no_unread_rows += u64::from(sequence == end.rows);
    }
    if sequence < end.rows {
        let withdrawals = std::mem::take(&mut progress.received);
        #[cfg(feature = "dev-log")]
        let mut selection = std::time::Duration::ZERO;
        let mut order = PassOrder { directory: owner.root().join("png-source"), owned: false, source: None, resolved: None,
            #[cfg(feature = "dev-log")] sources: 0,
            #[cfg(feature = "dev-log")] resolutions: 0,
            #[cfg(feature = "dev-log")] checked: 0,
            #[cfg(feature = "dev-log")] prefix_hits: 0,
            #[cfg(feature = "dev-log")] prefix_captures: 0,
            #[cfg(feature = "dev-log")] prefix_fallbacks: 0,
            #[cfg(feature = "dev-log")] prefix_us: 0,
            #[cfg(feature = "dev-log")] source_rows: 0,
        };
        // Evaluation needs mutable Progress while this pass borrows the file.
        let mut provenance = std::mem::take(&mut progress.provenance);
        let result = (|| -> io::Result<()> {
            let path = owner.root().join("raw/image_provenance.jsonl");
            #[cfg(feature = "dev-log")]
            let mut scanning = std::time::Instant::now();
            let file = provenance.file(&path)?;
            let mut rows = Rows::resume_file(file, sequence, offset, end)?;
            let mut last_epoch = None;
            let mut candidates = super::RevokedImages::default();
            let mut selected_rows = Vec::new();
            let mut finish_rows = |rows: &mut Vec<Occurrence>, progress: &mut Progress| -> io::Result<()> {
                crate::platform::windows::trace_result!(CorrectionEvaluate, [0, 0, committed], {
                    evaluate(&snapshot, rows, progress, &mut order)
                })?;
                for occurrence in rows.drain(..) {
                    let mut state = occurrence.state;
                    if matches!(state, Disposition::Forbidden)
                        && let ImageEvidence::Capture { id, captured, .. } = occurrence.row.evidence
                    {
                        if progress.withdrawn(id) || withdraw(owner, Some(snapshot.clock), id, captured)? {
                            progress.mark_active(id, captured);
                            state = Disposition::Rejected;
                        }
                    }
                    #[cfg(test)]
                    if retry && occurrence.sequence == progress.last_pending_seq {
                        if let ImageEvidence::Capture { admission, bounds, .. } = occurrence.row.evidence {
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
                        && let ImageEvidence::Capture { id, .. } = occurrence.row.evidence
                    {
                        #[cfg(feature = "dev-log")]
                        { rejected += 1; }
                        candidates.files.insert(occurrence.row.file);
                        candidates.frames.insert(id);
                        if candidates.frames.len() == crate::package::revocation::journal::CHUNK_RECORDS {
                            #[cfg(feature = "dev-log")]
                            { rewrites += 1; }
                            crate::platform::windows::trace_result!(CorrectionRewrite, [0, 0, committed], {
                                reconcile(std::mem::take(&mut candidates))
                            })?;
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
                    rows = Rows::resume_file(file, sequence, offset, end)?;
                }
                let Some(value) = rows.next(&|| snapshot.check())? else { break; };
                #[cfg(feature = "dev-log")]
                { read_rows += 1; bytes_read += rows.last_size(); }
                let start = (sequence, offset);
                sequence = value["seq"].as_u64().ok_or_else(invalid)?;
                offset = offset.checked_add(rows.last_size()).ok_or_else(invalid)?;
                let row = ImageProvenance::parse(&value)?;
                let fresh = sequence > progress.sequence;
                let recheck_pending = retry && pending.is_some_and(|(before, _)| sequence > before && sequence <= progress.last_pending_seq);
                let mut selected = fresh || recheck_pending;
                let mut state = Disposition::Allowed;
                if let ImageEvidence::Capture { id, admission, bounds, .. } = row.evidence {
                    if fresh {
                        let (epoch, latest) = prefix_bounds.unwrap_or((admission, bounds.latest));
                        prefix_bounds = Some((epoch.max(admission), latest.max(bounds.latest)));
                    }
                    if withdrawals.contains(id) {
                        state = Disposition::Rejected;
                        selected = true;
                    }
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
                selected_rows.push(Occurrence { start, sequence, row, state });
                if selected_rows.len() == crate::package::revocation::journal::CHUNK_RECORDS {
                    #[cfg(feature = "dev-log")]
                    { selection += scanning.elapsed(); }
                    finish_rows(&mut selected_rows, progress)?;
                    #[cfg(feature = "dev-log")]
                    { scanning = std::time::Instant::now(); }
                }
            }
            #[cfg(feature = "dev-log")]
            { selection += scanning.elapsed(); }
            if !selected_rows.is_empty() { finish_rows(&mut selected_rows, progress)?; }
            if !candidates.frames.is_empty() {
                #[cfg(feature = "dev-log")]
                { rewrites += 1; }
                crate::platform::windows::trace_result!(CorrectionRewrite, [0, 0, committed], {
                    reconcile(candidates)
                })?;
            }
            Ok(())
        })();
        progress.provenance = provenance;
        #[cfg(feature = "dev-log")]
        {
            let counts = &mut progress.counts;
            let selected = progress.evaluated - selected_before;
            counts.selected += selected;
            counts.checked += order.checked;
            counts.provenance_opens = progress.provenance.opens();
            counts.evidence_opens = progress.png_prefix.opens();
            counts.prefix_hits += order.prefix_hits;
            counts.prefix_captures += order.prefix_captures;
            counts.prefix_fallbacks += order.prefix_fallbacks;
            counts.prefix_us += order.prefix_us;
            counts.selection_us += selection.as_micros();
            counts.read_rows += read_rows;
            counts.read_bytes += bytes_read;
            counts.full += u64::from(read_rows == end.rows);
            #[cfg(test)]
            if read_rows == end.rows {
                crate::platform::windows::video_diagnostics::fixture_full_pass(|| serde_json::json!({
                    "pass":counts.passes, "revision":snapshot.prefix.revision(), "rows":read_rows, "bytes":bytes_read,
                    "history_rows":snapshot.prefix.readable_prefix().rows, "history_bytes":snapshot.prefix.readable_prefix().bytes,
                    "new_rows":end.rows.saturating_sub(progress.sequence), "retry":retry, "withdrawal":!withdrawals.is_empty(),
                    "changes":changes.is_some(), "selected":selected, "checked":order.checked, "rejected":rejected,
                    "provenance_opens":counts.provenance_opens, "evidence_opens":counts.evidence_opens,
                    "prefix_hits":order.prefix_hits, "prefix_captures":order.prefix_captures,
                    "prefix_fallbacks":order.prefix_fallbacks, "prefix_us":order.prefix_us,
                    "selection_us":selection.as_micros(), "rewrites":rewrites
                }));
            }
            counts.no_candidates += u64::from(selected == 0);
            counts.rejected += rejected;
            counts.source_orders += order.sources;
            counts.resolved_orders += order.resolutions;
            counts.source_rows += order.source_rows;
            counts.rewrite_requests += rewrites;
        }
        let cleanup = order.clear();
        if let Err(error) = result {
            progress.received.include(withdrawals);
            return Err(error);
        }
        cleanup?;
    }
    progress.prefix_bounds = prefix_bounds;
    progress.sequence = end.rows;
    progress.offset = end.bytes;
    progress.wait = waiting;
    progress.first_pending = first_pending;
    progress.last_pending_seq = last_pending_seq;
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
    sender.send(RepairUpdate::Epoch(entry(1, None, 1)));
    sender.send(RepairUpdate::Epoch(entry(1, Some(SessionTimeUs(2)), 2)));
    for id in 2..=channel::CAPACITY as u64 {
        sender.send(RepairUpdate::Epoch(entry(id, None, id + 1)));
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
    let mut progress = Progress { withdrawals: Some(receiver), ..Default::default() };
    let frame = |seq| FrameId { monitor: MonitorId(1), epoch: CaptureEpoch(1), sequence: FrameSequence(seq) };
    for (seq, captured) in [(1, 49), (2, 50)] {
        sender.send(Withdrawal { id: frame(seq), captured: SessionTimeUs(captured) });
    }
    assert!(dirty_pending(&progress));
    progress.receive_events();
    assert!(dirty_pending(&progress));
    progress.expire(SessionTimeUs(60_000_050));
    assert!(progress.withdrawn(frame(1)));
    assert_eq!(progress.active.preceding(frame(1)).unwrap().2, None);
    assert_eq!(progress.active.preceding(frame(2)).unwrap().2, Some(SessionTimeUs(50)));
    assert!(progress.withdrawn(frame(2)));
    sender.send(Withdrawal { id: frame(3), captured: SessionTimeUs(49) });
    let (_, issued) = progress.receive_updates();
    assert!(!dirty_pending(&progress));
    assert!(progress.withdrawn(frame(3)));
    assert_eq!(progress.withdrawal_revision(), 3);
    progress.expire(SessionTimeUs(120_000_050));
    assert!(progress.withdrawn(frame(3)));
    assert_eq!(progress.active.preceding(frame(3)).unwrap().2, None);
    assert!(!dirty_pending(&progress));
    let sealed = progress.finish();
    for seq in 1..=3 { assert!(sealed.contains(frame(seq))); }
    // Source-issued corrections remain due for published uses across the local sweep.
    for seq in 1..=3 { assert!(issued.contains(frame(seq))); }
}
