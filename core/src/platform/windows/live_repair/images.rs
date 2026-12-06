//! PNG corrections execute on the existing PNG owner, between publication
//! operations. Withdrawal follows immutable capture identity, not digest bytes.
use super::*;
use crate::{capture::frame::FrameMetadata, package::metadata::ImageFile, protocol::FrameId};

mod occurrences;
pub use occurrences::Progress;
pub(super) use occurrences::{dirty_epoch, dirty_pending};

fn marker(root: &Path, id: FrameId) -> PathBuf {
    root.join("live_repair/withdrawn_frames").join(format!("{}-{}-{}", id.monitor.0, id.epoch.0, id.sequence.0))
}
pub(super) fn withdrawn(root: &Path, id: FrameId) -> io::Result<bool> { marker(root, id).try_exists() }
fn withdraw(owner: &Handle, id: FrameId) -> io::Result<()> {
    match fs::File::create_new(marker(owner.root(), id)) {
        Ok(file) => {
            file.sync_all()?;
            let links = super::bundles::frame_links(owner,id).join("video");
            if links.try_exists()? {
                for link in fs::read_dir(links)? {
                    let name = link?.file_name().into_string().map_err(|_| invalid())?;
                    super::bundles::dirty(owner,&name,true)?;
                }
            }
            occurrences::dirty_frame(owner, id)?;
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
        let mut history = match snapshot.history(self, metadata.admission, snapshot.fence, Some(bounds))? {
            cache::Lookup::Ready(history) => history,
            cache::Lookup::Pending(wait) => return Ok(Permission::Pending(wait)),
        };
        let allowed = history.permits_capture(metadata.admission.0, SelectedSourceKind::Ordinary, bounds,
            metadata.id, &|| snapshot.check())?;
        if !allowed { withdraw(self, metadata.id)?; }
        Ok(Permission::Decided(allowed))
    }
    /// Called only by the existing PNG writer, with its flushed sequence.
    pub fn correct_images(&self, images: &mut Vec<ImageFile>, progress: &mut Progress,
        committed: u64) -> io::Result<ImageCorrection> {
        match occurrences::correct(self, images, progress, committed) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && self.0.worker.stop_requested() => Ok(ImageCorrection::Stopped),
            result => result,
        }
    }
    pub fn images_dirty(&self) -> io::Result<bool> { dirty_pending(self) }
}
