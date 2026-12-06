//! The PNG writer owns the cursor and dispositions. Other owners may only
//! publish coalescing dirty names after complete immutable dependencies exist.
use super::*;
use crate::package::revocation::rows::Rows;
use repair::{ImageEvidence, ImageProvenance};

#[derive(Default)]
pub struct Progress {
    sequence: u64, offset: u64, wait: WaitFor, registration: u64, history: u64,
    #[cfg(any(test, feature = "dev-log"))] pub pending_rows: u64,
    #[cfg(any(test, feature = "dev-log"))] pub evaluated: u64,
    #[cfg(any(test, feature = "dev-log"))] pub digest_links: u64,
    #[cfg(test)] after_link: Option<Box<dyn FnOnce(&Handle) -> io::Result<()> + Send>>,
    #[cfg(test)] after_claim: Option<Box<dyn FnOnce(&Handle) -> io::Result<()> + Send>>,
    #[cfg(test)] after_delete: Option<Box<dyn FnOnce(&Handle) + Send>>,
}
impl Progress {
    pub fn sequence(&self) -> u64 { self.sequence }
    pub fn report_operations(&self) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("approval_repair", "action=png_operations ingested={} evaluated={} pending_rows={} digest_links={}",
            self.sequence, self.evaluated, self.pending_rows, self.digest_links);
    }
    #[cfg(test)] pub fn fixture_after_link(&mut self, hook: impl FnOnce(&Handle) -> io::Result<()> + Send + 'static) { self.after_link = Some(Box::new(hook)); }
    #[cfg(test)] pub fn fixture_after_delete(&mut self, hook: impl FnOnce(&Handle) + Send + 'static) { self.after_delete = Some(Box::new(hook)); }
    #[cfg(test)] pub fn fixture_after_claim(&mut self, hook: impl FnOnce(&Handle) -> io::Result<()> + Send + 'static) { self.after_claim = Some(Box::new(hook)); }
}
#[derive(Serialize, Deserialize)]
enum Disposition { Pending, Allowed { decision: Option<u64>, end: Option<SessionTimeUs> }, Rejected, Ignored }
#[derive(Serialize, Deserialize)]
struct Pending { wait: WaitFor, registration: u64, history: u64 }
fn sequence(name: &str) -> io::Result<u64> {
    let value = name.parse::<u64>().map_err(|_| invalid())?;
    if value == 0 || value.to_string() != name { return Err(invalid()); } Ok(value)
}
fn mark(path: &Path) -> io::Result<()> {
    match fs::File::create_new(path) {
        Ok(file) => crate::platform::windows::trace_result!(CorrectionMarkSync, [0; 3], { file.sync_all() }),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}
fn record(root: &Path, name: &str) -> io::Result<ImageProvenance> {
    sequence(name)?;
    read_json(&root.join("png-occurrences").join(name).join("DEPENDENCY.json"))
}
fn digest(file: &str) -> io::Result<&str> {
    // The parser validated the complete canonical artifact path.
    Path::new(file).file_name().and_then(|name| name.to_str()).ok_or_else(invalid)
}
fn dirty(root: &Path, name: &str) -> io::Result<()> {
    sequence(name)?; mark(&root.join("dirty-png").join(name))
}
pub fn dirty_pending(owner: &Handle) -> io::Result<bool> {
    Ok(fs::read_dir(owner.0.root.join("dirty-png"))?.next().transpose()?.is_some())
}
pub fn dirty_epoch(root: &Path, epoch: u64, impact: Option<SessionTimeUs>) -> io::Result<()> {
    let links = root.join("epoch-png").join(epoch.to_string());
    if !links.try_exists()? { return Ok(()); }
    for link in fs::read_dir(links)? {
        let name = link?.file_name().into_string().map_err(|_| invalid())?;
        let row = record(root, &name)?;
        let ImageEvidence::Ordinary { admission, bounds, .. } = row.evidence else { return Err(invalid()); };
        if admission.0 != epoch { return Err(invalid()); }
        if impact.is_none_or(|at| at <= bounds.latest) { dirty(root, &name)?; }
    }
    Ok(())
}
pub(super) fn dirty_frame(owner: &Handle, id: FrameId) -> io::Result<()> {
    let links = super::super::bundles::frame_links(owner, id).join("png");
    if !links.try_exists()? { return Ok(()); }
    for link in fs::read_dir(links)? {
        let name = link?.file_name().into_string().map_err(|_| invalid())?;
        let row = record(&owner.0.root, &name)?;
        if !matches!(row.evidence, ImageEvidence::Ordinary { id: actual, .. } if actual == id) { return Err(invalid()); }
        dirty(&owner.0.root, &name)?;
    }
    Ok(())
}
fn link(directory: &Path, name: &str) -> io::Result<()> {
    crate::platform::windows::trace_result!(CorrectionLink, [0; 3], { fs::create_dir_all(directory)?; mark(&directory.join(name)) })
}
fn ingest(owner: &Handle, progress: &mut Progress, committed: u64) -> io::Result<()> {
    if committed < progress.sequence { return Err(invalid()); }
    if committed == progress.sequence { return Ok(()); }
    let mut rows = Rows::resume(&owner.root().join("raw/image_provenance.jsonl"), progress.sequence, progress.offset)?;
    while progress.sequence < committed {
        owner.check_snapshot(true)?;
        let value = rows.next(&|| owner.check_snapshot(true))?.ok_or_else(invalid)?;
        let row = ImageProvenance::parse(&value)?;
        let next = progress.sequence.checked_add(1).ok_or_else(invalid)?;
        let name = next.to_string();
        let directory = owner.0.root.join("png-occurrences").join(&name);
        fs::create_dir(&directory)?;
        crate::platform::windows::trace_result!(CorrectionDependency, [0, 0, next], { write_json(&directory.join("DEPENDENCY.json"), &row) })?;
        crate::platform::windows::trace_result!(CorrectionInitialState, [0, 0, next], { write_json(&directory.join("STATE.json"), &Disposition::Pending) })?;
        link(&owner.0.root.join("digest-png").join(digest(&row.file)?), &name)?;
        if let ImageEvidence::Ordinary { id, admission, .. } = row.evidence {
            link(&owner.0.root.join("epoch-png").join(admission.0.to_string()), &name)?;
            let before = owner.capture_revision();
            link(&super::super::bundles::frame_links(owner, id).join("png"), &name)?;
            if withdrawn(owner.root(), id)? || before != owner.capture_revision() && withdrawn(owner.root(), id)? {
                dirty(&owner.0.root, &name)?;
            }
        }
        #[cfg(test)]
        if let Some(hook) = progress.after_link.take() { hook(owner)?; }
        // Always selected, including an epoch dispatch that preceded the link.
        dirty(&owner.0.root, &name)?;
        mark(&owner.0.root.join("touched-png").join(digest(&row.file)?))?;
        progress.offset = rows.position()?;
        progress.sequence = next;
    }
    Ok(())
}
fn evaluate(owner: &Handle, snapshot: &Snapshot, row: &ImageProvenance, state: &Disposition)
    -> io::Result<(Disposition, WaitFor)> {
    let (id, admission, bounds) = match row.evidence {
        ImageEvidence::Elevated { published } => return Ok((if published {
            Disposition::Allowed { decision: None, end: None }
        } else { Disposition::Ignored }, WaitFor::default())),
        ImageEvidence::Ordinary { id, admission, bounds } => (id, admission, bounds),
    };
    if withdrawn(owner.root(), id)? { return Ok((Disposition::Rejected, WaitFor::default())); }
    let epoch = match owner.read_epoch(admission) {
        Ok(epoch) => epoch,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Disposition::Pending, WaitFor::epoch())),
        Err(error) => return Err(error),
    };
    let wait = WaitFor::image(bounds.latest, snapshot.fence, epoch.end)?;
    if wait.pending() { return Ok((Disposition::Pending, wait)); }
    let identity = owner.0.history.proof_identity(admission.0, None)?;
    if let Disposition::Allowed { decision: Some(decision), end } = state
        && identity.is_some_and(|identity| identity.0 == *decision) && *end == epoch.end {
        return Ok((Disposition::Allowed { decision: Some(*decision), end: *end }, WaitFor::default()));
    }
    let mut history = match snapshot.history(owner, admission, snapshot.fence, Some(bounds))? {
        cache::Lookup::Ready(history) => history,
        cache::Lookup::Pending(wait) => return Ok((Disposition::Pending, wait)),
    };
    let allowed = history.permits_capture(admission.0, SelectedSourceKind::Ordinary, bounds, id, &|| snapshot.check())?;
    let state = if allowed {
        let identity = owner.0.history.proof_identity(admission.0, Some(history.revision()))?;
        Disposition::Allowed { decision: identity.map(|identity| identity.0), end: epoch.end }
    } else { withdraw(owner, id)?; Disposition::Rejected };
    Ok((state, WaitFor::default()))
}
fn authority(owner: &Handle) -> io::Result<(u64, u64, u64)> {
    Ok((owner.registration_state()?.0, owner.capture_revision(), owner.history_revision()))
}
pub(super) fn correct(owner: &Handle, images: &mut Vec<ImageFile>, progress: &mut Progress,
    committed: u64) -> io::Result<ImageCorrection> {
    owner.check_snapshot(true)?;
    crate::platform::windows::trace_result!(CorrectionIngest, [0, 0, committed], { ingest(owner, progress, committed) })?;
    if committed == 0 { return Ok(ImageCorrection::Complete); }
    let mut snapshot = owner.snapshot(true)?;
    let wait = crate::platform::windows::trace_result!(CorrectionPrepare, [0, 0, committed], { snapshot.prepare_history() })?;
    if wait.pending() { return Ok(ImageCorrection::Pending(wait)); }
    let observed = authority(owner)?;
    let registration = owner.registration_revision();
    let mut waiting = progress.wait;
    #[cfg(feature = "dev-log")]
    let pending_timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::CorrectionPending, [0, 0, committed]);
    if waiting.reached(Some(snapshot.fence))
        || waiting.epoch_registration && progress.registration != registration
        || waiting.history && progress.history != observed.2 {
        waiting = WaitFor::default();
        for entry in fs::read_dir(owner.0.root.join("pending-png"))? {
            snapshot.check()?;
            #[cfg(any(test, feature = "dev-log"))] { progress.pending_rows = progress.pending_rows.saturating_add(1); }
            let entry = entry?; let name = entry.file_name().into_string().map_err(|_| invalid())?;
            sequence(&name)?;
            let pending: Pending = read_json(&entry.path())?;
            if pending.wait.reached(Some(snapshot.fence))
                || pending.wait.epoch_registration && pending.registration != registration
                || pending.wait.history && pending.history != observed.2 {
                dirty(&owner.0.root, &name)?;
                fs::remove_file(entry.path())?;
            } else { waiting.merge(pending.wait); }
        }
    }
    #[cfg(feature = "dev-log")] drop(pending_timing);
    #[cfg(feature = "dev-log")]
    let dirty_timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::CorrectionDirty, [0, 0, committed]);
    // Observe before evaluation: a publication during it must remain ready.
    progress.registration = registration;
    progress.history = observed.2;
    let mut pending_removed = false;
    for entry in fs::read_dir(owner.0.root.join("dirty-png"))? {
        snapshot.check()?;
        let entry = entry?; let name = entry.file_name().into_string().map_err(|_| invalid())?;
        sequence(&name)?;
        let claim = owner.0.root.join("work-png").join(&name);
        if claim.try_exists()? { continue; }
        fs::rename(entry.path(), &claim)?;
        #[cfg(test)]
        if let Some(hook) = progress.after_claim.take() { hook(owner)?; }
        let row = record(&owner.0.root, &name)?;
        let path = owner.0.root.join("png-occurrences").join(&name).join("STATE.json");
        let previous: Disposition = read_json(&path)?;
        let before = (owner.registration_revision(), owner.history_revision());
        #[cfg(any(test, feature = "dev-log"))] { progress.evaluated = progress.evaluated.saturating_add(1); }
        let (state, wait) = crate::platform::windows::trace_result!(CorrectionEvaluate, [0, 0, committed], { evaluate(owner, &snapshot, &row, &previous) })?;
        crate::platform::windows::trace_result!(CorrectionState, [0, 0, committed], { replace_json(&path, &state, &|| snapshot.check()) })?;
        mark(&owner.0.root.join("touched-png").join(digest(&row.file)?))?;
        let pending = owner.0.root.join("pending-png").join(&name);
        if pending.try_exists()? { fs::remove_file(&pending)?; pending_removed = true; }
        if wait.pending() {
            waiting.merge(wait);
            write_json(&pending, &Pending { wait, registration: before.0, history: before.1 })?;
            fs::remove_file(&claim)?;
        }
    }
    #[cfg(feature = "dev-log")] drop(dirty_timing);
    #[cfg(feature = "dev-log")]
    let digest_timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::CorrectionDigest, [0, 0, committed]);
    // A fresh reduction per pass; an old allowed bit is never retained.
    snapshot.prepare_directory()?;
    let decisions = repair::ImageDecisions::create(&snapshot.directory.join("image-decisions"))?;
    let deleted = repair::ImageDecisions::create(&snapshot.directory.join("image-deleted"))?;
    let mut removed = false;
    let deletion = (|| -> io::Result<()> {
    for entry in fs::read_dir(owner.0.root.join("touched-png"))? {
        snapshot.check()?;
        let entry = entry?; let name = entry.file_name().into_string().map_err(|_| invalid())?;
        let file = format!("raw/images/{name}");
        for link in fs::read_dir(owner.0.root.join("digest-png").join(&name))? {
            snapshot.check()?;
            #[cfg(any(test, feature = "dev-log"))] { progress.digest_links = progress.digest_links.saturating_add(1); }
            let occurrence = link?.file_name().into_string().map_err(|_| invalid())?;
            let row = record(&owner.0.root, &occurrence)?;
            if row.file != file { return Err(invalid()); }
            let state: Disposition = read_json(&owner.0.root.join("png-occurrences").join(&occurrence).join("STATE.json"))?;
            match state {
                Disposition::Allowed { .. } | Disposition::Pending => decisions.record(&file, true)?,
                Disposition::Rejected => decisions.record(&file, false)?,
                Disposition::Ignored => {},
            }
        }
        if decisions.revoked(&file)? {
            for (index, path) in [owner.root().join(&file), owner.root().join(&file).with_extension("png.pending")].into_iter().enumerate() {
                snapshot.check()?;
                match fs::remove_file(path) {
                    Ok(()) => {}, Err(error) if error.kind() == io::ErrorKind::NotFound => {}, Err(error) => return Err(error),
                }
                if index == 0 {
                    // No Stop check between removal and its inventory fact.
                    // Failure to record this is a real IO failure, not Stop.
                    deleted.record(&file, false)?;
                    removed = true;
                    #[cfg(test)]
                    if let Some(hook) = progress.after_delete.take() { hook(owner); }
                }
            }
        }
        fs::remove_file(entry.path())?;
    }
    Ok(())
    })();
    let mut inventory_failure = None;
    if removed {
        // Complete the one inventory reconciliation even on Stop. The final
        // owner freezes this inventory before performing sealed correction.
        images.retain(|image| match deleted.revoked(&image.file) {
            Ok(revoked) => !revoked,
            Err(error) => { if inventory_failure.is_none() { inventory_failure = Some(error); } true },
        });
    }
    // A substantive deletion fault keeps priority. A cleanup fault must not
    // disappear behind an ordinary Interrupted/Stopped handoff.
    if let Err(error) = deletion {
        if error.kind() != io::ErrorKind::Interrupted { return Err(error); }
        if let Some(error) = inventory_failure { return Err(error); }
        return Err(error);
    }
    if let Some(error) = inventory_failure { return Err(error); }
    #[cfg(feature = "dev-log")] drop(digest_timing);
    #[cfg(feature = "dev-log")]
    let _cleanup_timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::CorrectionCleanup, [0, 0, committed]);
    let current = authority(owner)? == observed;
    for entry in fs::read_dir(owner.0.root.join("work-png"))? {
        snapshot.check()?;
        let entry = entry?; let name = entry.file_name().into_string().map_err(|_| invalid())?;
        if !current { dirty(&owner.0.root, &name)?; }
        fs::remove_file(entry.path())?;
    }
    if pending_removed {
        // A withdrawal can remove the last non-time dependency. Refresh only
        // on actual removal, never on an unrelated newly ingested occurrence.
        waiting = WaitFor::default();
        for entry in fs::read_dir(owner.0.root.join("pending-png"))? {
            snapshot.check()?;
            #[cfg(any(test, feature = "dev-log"))] { progress.pending_rows = progress.pending_rows.saturating_add(1); }
            let pending: Pending = read_json(&entry?.path())?; waiting.merge(pending.wait);
        }
    }
    progress.wait = waiting;
    if dirty_pending(owner)? {
        // Our own build/withdrawal may have created work without new input.
        owner.0.worker.pipeline_notify().correction_changed();
    }
    Ok(if waiting.pending() { ImageCorrection::Pending(waiting) } else { ImageCorrection::Complete })
}
