//! PNG corrections execute on the existing PNG owner, between publication
//! operations. Withdrawal follows immutable capture identity, not digest bytes.
use super::*;
use crate::{capture::frame::FrameMetadata, package::{metadata::ImageFile, revocation::{rows::Rows, timeline::Bounds}}, protocol::FrameId};

fn marker(root: &Path, id: FrameId) -> PathBuf {
    root.join("live_repair/withdrawn_frames").join(format!("{}-{}-{}", id.monitor.0, id.epoch.0, id.sequence.0))
}
pub(super) fn withdrawn(root: &Path, id: FrameId) -> io::Result<bool> { marker(root, id).try_exists() }
fn withdraw(owner: &Handle, id: FrameId) -> io::Result<()> {
    match fs::File::create_new(marker(owner.root(), id)) {
        Ok(file) => {
            file.sync_all()?;
            owner.0.capture_revision.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1)).map_err(|_| invalid())?;
            owner.0.worker.pipeline_notify().publish(super::super::pipeline::Event::Policy);
            owner.wake();
            Ok(())
        },
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}
impl Handle {
    pub fn image_withdrawn(&self, id: FrameId) -> io::Result<bool> { withdrawn(self.root(), id) }
    /// Pending names the evidence/epoch dependency. It must
    /// not create an irreversible withdrawal merely because time is pending.
    pub fn withdraw_capture(&self, id: FrameId) -> io::Result<()> { withdraw(self, id) }
    pub fn image_permission(&self, metadata: &FrameMetadata) -> io::Result<Permission> {
        // C6.4 permits omitting an unproved source during producer closure.
        // This is not a temporal revocation: do not persist a tombstone solely
        // because the long proof must transfer to the final owner at Stop.
        if self.0.worker.stop_requested() { return Ok(Permission::Decided(false)); }
        match self.image_permission_open(metadata) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && self.0.worker.stop_requested() => Ok(Permission::Decided(false)),
            result => result,
        }
    }
    fn image_permission_open(&self, metadata: &FrameMetadata) -> io::Result<Permission> {
        self.check_snapshot(true)?;
        if withdrawn(self.root(), metadata.id)? { return Ok(Permission::Decided(false)); }
        if metadata.coverage.is_some() { return Ok(Permission::Decided(true)); }
        let snapshot = self.snapshot(true)?;
        let epoch = match self.read_epoch(metadata.admission) {
            Ok(epoch) => epoch,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Permission::Pending(WaitFor::epoch())),
            Err(error) => return Err(error),
        };
        let bounds = repair::capture_bounds(metadata.source_t_us, metadata.source_uncertainty_us)?;
        let pending = WaitFor::image(bounds.latest, snapshot.fence, epoch.end)?;
        if pending.pending() { return Ok(Permission::Pending(pending)); }
        let mut history = snapshot.history(self, metadata.admission, snapshot.fence, &snapshot.directory.join("image"))?;
        let allowed = history.permits_capture(metadata.admission.0, SelectedSourceKind::Ordinary, bounds, &|| snapshot.check())?;
        if !allowed { withdraw(self, metadata.id)?; }
        Ok(Permission::Decided(allowed))
    }
    /// All provenance writes have been flushed by this same PNG owner. No
    /// concurrent writer or digest lookup can race these removals.
    pub fn correct_images(&self, images: &mut Vec<ImageFile>) -> io::Result<ImageCorrection> {
        match self.correct_images_open(images) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && self.0.worker.stop_requested() => Ok(ImageCorrection::Stopped),
            result => result,
        }
    }
    fn correct_images_open(&self, images: &mut Vec<ImageFile>) -> io::Result<ImageCorrection> {
        self.check_snapshot(true)?;
        let provenance = self.root().join("raw/image_provenance.jsonl");
        if !provenance.try_exists()? { return Ok(ImageCorrection::Complete); }
        let snapshot = self.snapshot(true)?;
        let decisions = repair::ImageDecisions::create(&snapshot.directory.join("image-decisions"))?;
        let mut rows = Rows::open(&provenance)?;
        let mut cached: Option<(AdmissionEpoch, History)> = None;
        let mut query = 0_u64;
        let mut pending = WaitFor::default();
        while let Some(row) = rows.next(&|| snapshot.check())? {
            if self.0.worker.stop_requested() { return Ok(ImageCorrection::Stopped); }
            let file = row["file"].as_str().ok_or_else(invalid)?;
            let source: SelectedSourceKind = serde_json::from_value(row["capture_source"].clone()).map_err(io::Error::other)?;
            if source == SelectedSourceKind::Elevated {
                if row["published"] == true { decisions.record(file, true)?; }
                continue;
            }
            let id: FrameId = serde_json::from_value(row["frame_id"].clone()).map_err(io::Error::other)?;
            let admission: AdmissionEpoch = serde_json::from_value(row["admission_epoch"].clone()).map_err(io::Error::other)?;
            let bounds: Bounds = repair::capture_bounds(SessionTimeUs(row["source_t_us"].as_i64().ok_or_else(invalid)?),
                serde_json::from_value(row["source_uncertainty_us"].clone()).map_err(io::Error::other)?)?;
            if withdrawn(self.root(), id)? { decisions.record(file, false)?; continue; }
            let epoch = match self.read_epoch(admission) {
                Ok(epoch) => epoch,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    pending.merge(WaitFor::epoch()); decisions.record(file, true)?; continue;
                }
                Err(error) => return Err(error),
            };
            let wait = WaitFor::image(bounds.latest, snapshot.fence, epoch.end)?;
            if wait.pending() {
                pending.merge(wait); decisions.record(file, true)?; continue;
            }
            if cached.as_ref().is_none_or(|(epoch, _)| *epoch != admission) {
                drop(cached.take());
                query = query.checked_add(1).ok_or_else(invalid)?;
                cached = Some((admission, snapshot.history(self, admission, snapshot.fence,
                    &snapshot.directory.join(format!("image-query-{query}")))?));
            }
            let allowed = cached.as_mut().ok_or_else(invalid)?.1.permits_capture(admission.0, source, bounds, &|| snapshot.check())?;
            if !allowed { withdraw(self, id)?; }
            decisions.record(file, allowed)?;
        }
        drop(cached);
        for entry in fs::read_dir(&decisions.directory)? {
            snapshot.check()?;
            let name = entry?.file_name().into_string().map_err(|_| invalid())?;
            let relative = format!("raw/images/{name}");
            if !decisions.revoked(&relative)? { continue; }
            for path in [self.root().join(&relative), self.root().join(&relative).with_extension("png.pending")] {
                match fs::remove_file(path) {
                    Ok(()) => {},
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                    Err(error) => return Err(error),
                }
            }
            images.retain(|image| image.file != relative);
        }
        Ok(if pending.pending() { ImageCorrection::Pending(pending) } else { ImageCorrection::Complete })
    }
}
