//! PNG corrections execute on the existing PNG owner, between publication
//! operations. Withdrawal follows immutable capture identity, not digest bytes.
use super::*;
use crate::protocol::FrameId;

mod occurrences;
pub use occurrences::Progress;
pub(super) use occurrences::dirty_pending;

/// Inclusive capture sequence ranges, ordered independently for each monitor and epoch.
/// The timestamp belongs to the minute sweep. PNG keeps the accepted identity
/// after that timestamp is cleared, through the final transfer to repair.
#[derive(Debug, Default)]
pub(in crate::platform::windows) struct Withdrawals {
    ranges: std::collections::BTreeMap<(crate::protocol::MonitorId, crate::protocol::CaptureEpoch, u64), (u64, Option<SessionTimeUs>)>,
}

impl Withdrawals {
    /// Combine IDs already attached to correction work. These batches are
    /// released with the operation and have no minute-cleanup cutoff.
    pub(in crate::platform::windows) fn include(&mut self, other: Self) {
        for ((monitor, epoch, start), (last, captured)) in other.ranges {
            let mut first = start;
            let mut end = last;
            if let Some((&(_, _, prior), &(previous_end, _))) =
                self.ranges.range((monitor, epoch, 0)..=(monitor, epoch, first)).next_back()
                && previous_end.saturating_add(1) >= first {
                self.ranges.remove(&(monitor, epoch, prior));
                first = prior;
                end = end.max(previous_end);
            }
            while let Some((&(_, _, next), &(next_end, _))) =
                self.ranges.range((monitor, epoch, first)..=(monitor, epoch, end.saturating_add(1))).next() {
                self.ranges.remove(&(monitor, epoch, next));
                end = end.max(next_end);
            }
            self.ranges.insert((monitor, epoch, first), (end, captured));
        }
    }
    pub(super) fn is_empty(&self) -> bool { self.ranges.is_empty() }
    pub(in crate::platform::windows) fn expire(&mut self, cutoff: SessionTimeUs) {
        self.ranges.retain(|_, (_, captured)| captured.is_none_or(|at| at >= cutoff));
    }
    fn preceding(&self, id: FrameId) -> Option<(u64, u64, Option<SessionTimeUs>)> {
        let key = |sequence| (id.monitor, id.epoch, sequence);
        self.ranges.range(key(0)..=key(id.sequence.0)).next_back()
            .map(|(key, &(end, captured))| (key.2, end, captured))
    }
    pub(in crate::platform::windows) fn contains(&self, id: FrameId) -> bool {
        self.preceding(id).is_some_and(|(_, end, _)| id.sequence.0 <= end)
    }
    // Age is checked once at the source. Delivery may cross a cleanup tick.
    pub(in crate::platform::windows) fn insert(&mut self, id: FrameId, captured: SessionTimeUs) -> bool {
        let captured = Some(captured);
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
pub(super) fn withdraw(owner: &Handle, origin: Option<ClockOrigin>, id: FrameId, captured: SessionTimeUs) -> io::Result<bool> {
    #[cfg(test)]
    let fixture_time = owner.0.fixture_withdrawal_time.get().copied();
    #[cfg(not(test))]
    let fixture_time = None;
    let now = match fixture_time {
        Some(now) => now,
        None => Handle::observation_at(origin)?.ok_or_else(invalid)?,
    };
    if captured.0 < now.0.saturating_sub(CLEANUP_PERIOD.as_micros() as i64) {
        return Ok(false);
    }
    owner.0.frames_commands.send(super::super::video::JournalCommand::Withdrawal { id, captured });
    owner.0.worker.pipeline_notify().withdraw_video(super::super::video::Withdrawal { id, captured });
    if let Some(mp4) = owner.0.mp4_withdrawals.get() { mp4.send(Withdrawal { id, captured }); }
    if let Some(png) = owner.0.png_withdrawals.get() { png.send(Withdrawal { id, captured }); }
    Ok(true)
}
impl Handle {
    /// Pending names the evidence/epoch dependency. It must
    /// not create an irreversible withdrawal merely because time is pending.
    #[cfg(test)]
    pub fn withdraw_capture(&self, id: FrameId, captured: SessionTimeUs) -> io::Result<bool> { withdraw(self, self.attempt_origin(), id, captured) }
    pub fn correct_current_stills(&self, writer: crate::package::journal::JournalFile, revoked: &RevokedImages)
        -> Result<crate::package::journal::JournalFile, crate::package::journal::JournalError> {
        // Standalone test journals do not enter through the Frames merge thread.
        #[cfg(test)]
        self.0.worker.bind_correction_input(super::super::controller::CorrectionOwner::History);
        repair::correct_current_stills(writer, self.root(), &revoked.files,
            &mut |id| Ok(revoked.frames.contains(&id)), &|| self.check())
    }

    pub fn correct_images(&self, clock: ClockOrigin, progress: &mut Progress, committed: crate::package::journal::ReadablePrefix,
        reconcile: impl FnMut(RevokedImages) -> io::Result<()>) -> io::Result<ImageCorrection> {
        match occurrences::correct(self, clock, progress, committed, reconcile) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && self.0.worker.stop_requested() => Ok(ImageCorrection::Stopped),
            result => result,
        }
    }
    pub fn images_dirty(&self, progress: &Progress) -> bool { dirty_pending(progress) }
}

/// Facts for the journal writer remain valid after the live withdrawal marks expire.
#[derive(Default)]
pub(in crate::platform::windows) struct RevokedImages {
    pub(in crate::platform::windows) files: std::collections::BTreeSet<String>,
    pub(in crate::platform::windows) frames: std::collections::HashSet<FrameId>,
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
