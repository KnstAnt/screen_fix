//! One monitor's open MP4 segment, and the bookkeeping of a finalized part
//! until Frames publication.

use windows::Win32::Media::MediaFoundation::*;

use crate::{
    package::metadata::{Geometry, SegmentEncoding, SegmentSummary},
    protocol::{MonitorId, SegmentId, SessionTimeUs},
    platform::windows::{ProbeError, mp4, slots, stage, unavailable},
};

use super::RecordedSlot;
type Rows = std::collections::BTreeMap<u64, slots::Row>;

/// Finalized segment and matching rows staged for Frames publication.
pub(super) struct Verifying {
    pub(super) summary: SegmentSummary,
    pub(super) index: Vec<slots::Row>,
    pub(super) verified: Option<mp4::Verified>,
}

pub(super) enum Closed {
    /// No part remains: an empty or revoked segment with its resolved rows.
    Resolved(Option<u64>),
    /// An open writer handed to PNG and its pending Frames index.
    Part { pending: Verifying, job: mp4::FinishJob, last: u64 },
}

pub(super) struct Segment {
    pub(super) id: SegmentId,
    pub(super) start: SessionTimeUs,
    offset: i64,
    encoding: SegmentEncoding,
    mux: mp4::Recording,
    index: Vec<(u64, i64, i64)>,
    pending: Option<(RecordedSlot, IMFSample, bool)>,
}

impl Segment {
    /// A segment whose media starts at `start`, PTS `offset` in 100 ns.
    pub(super) fn open(
        id: SegmentId, start: SessionTimeUs, offset: i64, encoding: SegmentEncoding, mux: mp4::Recording,
    ) -> Self {
        Self { id, start, offset, encoding, mux, index: Vec::new(), pending: None }
    }

    /// Drop the segment and remove its `.part`.
    pub(super) fn discard(self) -> Result<(), ProbeError> {
        self.mux.discard()
    }

    pub(super) fn push(&mut self, slot: RecordedSlot, sample: &IMFSample, idr: bool, rows: &Rows) -> Result<(), ProbeError> {
        if rows[&slot.slot].admission_epoch != self.encoding.admission_epoch {
            return Err(unavailable("An encoded slot changed admission inside its segment"));
        }
        if let Some((prior, picture, prior_idr)) = self.pending.take() {
            let duration = slot.pts.checked_sub(prior.pts)
                .filter(|&duration| duration > 0).ok_or_else(|| unavailable("The MP4 timestamps are not increasing"))?;
            self.write(prior, picture, duration, prior_idr)?;
        }
        self.pending = Some((slot, sample.clone(), idr));
        Ok(())
    }

    fn write(&mut self, slot: RecordedSlot, sample: IMFSample, duration: i64, idr: bool) -> Result<(), ProbeError> {
        let pts = slot.pts.checked_sub(self.offset)
            .filter(|&pts| pts >= 0).ok_or_else(|| unavailable("The segment-relative PTS is invalid"))?;
        stage(unsafe { sample.SetSampleTime(pts) }, "Set the segment-local PTS")?;
        stage(unsafe { sample.SetSampleDuration(duration) }, "Set the segment-local duration")?;
        stage(unsafe {
            sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, pts as u64)
        }, "Set the segment-local DTS")?;
        stage(unsafe {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, u32::from(idr))
        }, "Set verified H.264 sample attributes")?;
        if self.index.len() as u64 >= self.encoding.capacity.segment_pictures {
            return Err(unavailable("The open MP4 segment exceeded its frame index bound"));
        }
        self.mux.write(&sample)?;
        self.index.push((slot.slot, pts, duration));
        Ok(())
    }

    /// Write the last picture and transfer the compressed writer without finalizing it.
    pub(super) fn close(
        mut self, monitor: MonitorId, geometry: Geometry, bans: &super::super::context::BanSnapshot, rows: &mut Rows,
    ) -> Result<Closed, ProbeError> {
        let prohibited = |row: &slots::Row| row.prohibited(bans)
            .map_err(|error| super::io_error("Check the segment capture and display interval", error));
        for &(key, _, duration) in &self.index {
            let row = rows.get_mut(&key).expect("muxed slot remains staged until close");
            row.set_duration(duration);
            row.prohibited_use |= prohibited(row)?;
        }
        let mut suppressed = None;
        if let Some((slot, picture, idr)) = self.pending.take() {
            let row = rows.get_mut(&slot.slot).expect("pending picture remains staged");
            if row.withdrawn_for_repair || prohibited(row)? {
                row.withdraw(slots::Missing::ApprovalSuppressed);
                suppressed = Some(slot.slot);
            } else {
                let duration = slot.duration;
                self.write(slot, picture, duration, idr)?;
            }
        }
        if self.index.is_empty() {
            self.mux.discard()?;
            return Ok(Closed::Resolved(suppressed));
        }
        let expected = self.index.iter().map(|&(_, pts, duration)| (pts, duration)).collect();
        let job = self.mux.into_finish_job(self.id, expected, geometry.video_size,
            #[cfg(feature = "dev-log")] [u64::from(monitor.0), self.encoding.admission_epoch.0, u64::from(self.id.0)]);
        let last = suppressed.unwrap_or_else(|| self.index.last().unwrap().0);
        for (index, &(key, pts, duration)) in self.index.iter().enumerate() {
            rows.get_mut(&key).unwrap().verified(self.id, index as u64, pts, duration);
        }
        let pending = Verifying {
            summary: SegmentSummary {
                monitor, segment: self.id, common_start_us: self.start, frame_count: self.index.len() as u64,
                local_end_100ns: 0, published_bytes: None, geometry, encoding: Some(self.encoding),
            },
            index: Vec::new(), verified: None,
        };
        Ok(Closed::Part { pending, job, last })
    }
}

/// The mux owner suppressed every picture in this part.
pub(super) fn withdraw_revoked(rows: &mut [slots::Row]) {
    for row in rows { row.withdraw(slots::Missing::ApprovalSuppressed); }
}
