//! PNG corrections execute on the existing PNG owner, between publication
//! operations. Withdrawal follows immutable capture identity, not digest bytes.
use super::*;
use crate::{package::metadata::ImageFile, protocol::FrameId};

mod occurrences;
pub use occurrences::Progress;
pub(super) use occurrences::dirty_pending;

/// Inclusive capture sequence ranges, ordered independently for each monitor and epoch.
#[derive(Debug, Default)]
pub(in crate::platform::windows) struct Withdrawals {
    cutoff: Option<SessionTimeUs>,
    ranges: std::collections::BTreeMap<(crate::protocol::MonitorId, crate::protocol::CaptureEpoch, u64), (u64, SessionTimeUs)>,
}

impl Withdrawals {
    pub(super) fn expire(&mut self, cutoff: SessionTimeUs) {
        let cutoff = self.cutoff.map_or(cutoff, |prior| prior.max(cutoff));
        self.cutoff = Some(cutoff);
        self.ranges.retain(|_, (_, captured)| *captured >= cutoff);
    }
    fn preceding(&self, id: FrameId) -> Option<(u64, u64, SessionTimeUs)> {
        let key = |sequence| (id.monitor, id.epoch, sequence);
        self.ranges.range(key(0)..=key(id.sequence.0)).next_back()
            .map(|(key, &(end, captured))| (key.2, end, captured))
    }
    pub(in crate::platform::windows) fn contains(&self, id: FrameId) -> bool {
        self.preceding(id).is_some_and(|(_, end, _)| id.sequence.0 <= end)
    }
    fn insert(&mut self, id: FrameId, captured: SessionTimeUs) -> bool {
        let seq = id.sequence.0;
        let key = |sequence| (id.monitor, id.epoch, sequence);
        let start = match self.preceding(id) {
            Some((_, end, _)) if seq <= end => return false,
            Some((start, end, time)) if time == captured && end.checked_add(1) == Some(seq) => start,
            _ => seq,
        };
        let end = seq.checked_add(1).and_then(|next| {
            let next = key(next);
            if self.ranges.get(&next)?.1 != captured { return None; }
            self.ranges.remove(&next).map(|(end, _)| end)
        }).unwrap_or(seq);
        self.ranges.insert(key(start), (end, captured));
        true
    }
}
fn withdraw(owner: &Handle, id: FrameId, captured: SessionTimeUs) -> io::Result<bool> {
    {
        let mut state = owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        if state.withdrawals.cutoff.is_some_and(|cutoff| captured < cutoff) { return Ok(false); }
        let Some(next) = owner.capture_revision().checked_add(1) else {
            return if state.withdrawals.contains(id) { Ok(true) } else { Err(invalid()) };
        };
        if !state.withdrawals.insert(id, captured) { return Ok(true); }
        owner.0.capture_revision.store(next, Ordering::Release);
    }
    owner.0.worker.pipeline_notify().publish(super::super::pipeline::Event::Policy);
    owner.wake();
    Ok(true)
}
impl Handle {
    pub fn image_withdrawn(&self, id: FrameId) -> bool {
        self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).withdrawals.contains(id)
    }
    /// Recheck a retained, previously approved input after a confirmed capture
    /// withdrawal. Another capture's marker cannot withdraw this picture.
    pub fn image_withdrawn_since(&self, id: FrameId, checked: &mut u64) -> bool {
        let revision = self.capture_revision();
        if *checked == revision { return false; }
        let withdrawn = self.image_withdrawn(id);
        if !withdrawn { *checked = revision; }
        withdrawn
    }
    /// Pending names the evidence/epoch dependency. It must
    /// not create an irreversible withdrawal merely because time is pending.
    pub fn withdraw_capture(&self, id: FrameId, captured: SessionTimeUs) -> io::Result<()> { withdraw(self, id, captured).map(|_| ()) }
    pub fn correct_current_stills(&self, writer: crate::package::journal::JournalFile,
        targets: &std::collections::BTreeSet<String>)
        -> Result<(crate::package::journal::JournalFile, std::collections::BTreeSet<String>), crate::package::journal::JournalError> {
        repair::correct_current_stills(writer, self.root(), targets,
            &mut |id| Ok(self.image_withdrawn(id)), &|| self.check())
    }

    /// Called only by the existing PNG writer, with its flushed sequence.
    pub fn correct_images(&self, images: &mut Vec<ImageFile>, progress: &mut Progress,
        committed: crate::package::journal::ReadablePrefix,
        reconcile: impl FnMut(std::collections::BTreeSet<String>) -> io::Result<std::collections::BTreeSet<String>>) -> io::Result<ImageCorrection> {
        match occurrences::correct(self, images, progress, committed, reconcile) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && self.0.worker.stop_requested() => Ok(ImageCorrection::Stopped),
            result => result,
        }
    }
    pub fn images_dirty(&self, progress: &Progress) -> bool { dirty_pending(self, progress) }
}

#[cfg(test)]
#[test]
fn withdrawal_ranges_merge_only_adjacent_sequences_in_the_same_epoch_and_monitor() {
    use crate::protocol::{CaptureEpoch, FrameSequence, MonitorId};
    let id = |monitor, epoch, sequence| FrameId {
        monitor: MonitorId(monitor), epoch: CaptureEpoch(epoch), sequence: FrameSequence(sequence),
    };
    let mut set = Withdrawals::default();
    for seq in [0, 2, u64::MAX, u64::MAX - 1] {
        assert!(set.insert(id(1, 2, seq), SessionTimeUs(10)));
    }
    assert_eq!(set.ranges.len(), 3);
    assert!(!set.contains(id(1, 2, 1)));
    assert!(set.insert(id(1, 2, 1), SessionTimeUs(10)));
    assert_eq!(set.ranges.len(), 2);
    assert!(!set.insert(id(1, 2, 2), SessionTimeUs(10)));
    assert!(!set.contains(id(0, 2, 1)));
    assert!(!set.contains(id(1, 3, 1)));
    assert!(set.insert(id(1, 2, 3), SessionTimeUs(11)));
    set.expire(SessionTimeUs(10));
    assert!(set.contains(id(1, 2, 2)));
    set.expire(SessionTimeUs(11));
    assert!(!set.contains(id(1, 2, 2)));
    assert!(set.contains(id(1, 2, 3)));
}
