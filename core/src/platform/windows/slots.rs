//! An integer encoding timeline tied to one admission epoch.

use std::{cell::Cell, sync::Arc};

use serde::Serialize;

use crate::{
    capture::frame::{ApprovalGeneration, FrameCoverage, FrameMetadata},
    package::metadata::SelectedSourceKind,
    protocol::{AdmissionEpoch, FrameId, GeometryEpoch, MonitorId, SegmentId, SessionTimeUs, UncertaintyUs},
};

use super::{ProbeError, unavailable};

#[derive(Clone, Copy)]
pub(super) struct Timeline {
    origin: SessionTimeUs,
    fps: u32,
    first: u64,
}

impl Timeline {
    pub(super) fn new(origin: SessionTimeUs, fps: u32) -> Result<Self, ProbeError> {
        if fps == 0 || fps > 1_000_000 {
            return Err(unavailable("Invalid video slot frame rate"));
        }
        Ok(Self { origin, fps, first: 0 })
    }

    pub(super) fn with_first(mut self, first: u64) -> Self {
        self.first = first;
        self
    }

    pub(super) fn first(self) -> u64 {
        self.first
    }

    pub(super) fn slot(self, index: u64) -> Result<Slot, ProbeError> {
        let next = index.checked_add(1).ok_or_else(range)?;
        Ok(Slot {
            index,
            start: self.boundary(index)?,
            end: self.boundary(next)?,
        })
    }

    /// Number of slots partially or fully elapsed when admission closes.
    /// A cutoff exactly at a boundary excludes the next slot.
    pub(super) fn closed_prefix(self, cutoff: SessionTimeUs) -> Result<u64, ProbeError> {
        let elapsed = i128::from(cutoff.0) - i128::from(self.origin.0);
        if elapsed <= 0 {
            return Ok(self.first);
        }
        let remaining = (elapsed * i128::from(self.fps) + 999_999).div_euclid(1_000_000);
        let mut candidate = self.first.checked_add(u64::try_from(remaining).map_err(|_| range())?).ok_or_else(range)?;
        if candidate > self.first && self.boundary(candidate - 1)? >= cutoff {
            candidate -= 1;
        }
        Ok(candidate)
    }

    pub(super) fn containing(self, time: SessionTimeUs) -> Result<u64, ProbeError> {
        let end = time.0.max(self.origin.0).checked_add(1).ok_or_else(range)?;
        self.closed_prefix(SessionTimeUs(end))?.checked_sub(1).ok_or_else(range)
    }

    fn boundary(self, index: u64) -> Result<SessionTimeUs, ProbeError> {
        let offset = i128::from(index.checked_sub(self.first).ok_or_else(range)?) * 1_000_000 / i128::from(self.fps);
        let time = i64::try_from(i128::from(self.origin.0) + offset).map_err(|_| range())?;
        Ok(SessionTimeUs(time))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Slot {
    pub index: u64,
    pub start: SessionTimeUs,
    pub end: SessionTimeUs,
}

impl Slot {
    pub(super) fn pts(self) -> Result<i64, ProbeError> {
        self.start.0.checked_mul(10).ok_or_else(range)
    }

    pub(super) fn duration(self, cutoff: Option<SessionTimeUs>) -> Result<i64, ProbeError> {
        let end = cutoff.map_or(self.end, |cutoff| self.end.min(cutoff));
        end.0.checked_sub(self.start.0)
            .and_then(|duration| duration.checked_mul(10))
            .filter(|&duration| duration > 0)
            .ok_or_else(range)
    }
}

const CAPTURE_PRESSURE: u64 = 1;
const QUEUE_PRESSURE: u64 = 2;
const CHANGED_LATE: u64 = 4;
const TAG_BITS: u32 = 4;
const TAG_MASK: u64 = (1 << TAG_BITS) - 1;

#[derive(Clone, Copy)]
pub(super) enum CaptureMark { Conversion, Queue, Changed }

pub(super) struct TimedMark {
    epoch: AdmissionEpoch,
    time: SessionTimeUs,
    kind: CaptureMark,
}

impl CaptureMark {
    pub(super) fn send(self, sender: &super::pipeline::channel::Sender<TimedMark>, epoch: AdmissionEpoch,
        time: SessionTimeUs, counters: &mut crate::package::metadata::CaptureCounters) {
        let mark = TimedMark { epoch, time, kind: self };
        if matches!(sender.send_counted(mark, |_| ()), super::pipeline::channel::Delivery::Evicted(())) {
            counters.video_evidence_evicted = counters.video_evidence_evicted.saturating_add(1);
        }
    }
}

pub(super) struct CaptureMarks {
    pub receive: super::pipeline::channel::Receiver<TimedMark>,
    pub future: Option<TimedMark>,
}

impl CaptureMarks {
    pub(super) fn apply(&mut self, epoch: AdmissionEpoch, timeline: Timeline, evidence: &Evidence) -> Result<(), ProbeError> {
        let start = timeline.slot(timeline.first())?.start;
        for _ in 0..evidence.slots() {
            let Some(mark) = self.future.take().or_else(|| self.receive.try_recv().ok()) else { break };
            if mark.epoch > epoch {
                self.future = Some(mark);
                break;
            }
            if mark.epoch == epoch && mark.time >= start {
                let slot = timeline.containing(mark.time)?;
                match mark.kind {
                    CaptureMark::Conversion => evidence.capture_pressure(slot),
                    CaptureMark::Queue => evidence.queue_pressure(slot),
                    CaptureMark::Changed => evidence.changed_late(slot),
                }
            }
        }
        Ok(())
    }
}

/// Per-slot capture evidence in a ring that covers at least the staged slot bound.
pub(super) struct Evidence(Box<[Cell<u64>]>);

impl Evidence {
    pub(super) fn new(slots: u64) -> Self {
        Self((0..slots.max(1)).map(|_| Cell::new(0)).collect())
    }

    pub(super) fn slots(&self) -> u64 {
        self.0.len() as u64
    }

    fn cell(&self, slot: u64) -> &Cell<u64> {
        &self.0[(slot % self.slots()) as usize]
    }

    pub(super) fn capture_pressure(&self, slot: u64) {
        self.mark(slot, CAPTURE_PRESSURE);
    }

    pub(super) fn queue_pressure(&self, slot: u64) {
        self.mark(slot, QUEUE_PRESSURE);
    }

    pub(super) fn changed_late(&self, slot: u64) {
        self.mark(slot, CHANGED_LATE);
    }

    pub(super) fn pressure(&self, slot: u64) -> Option<Missing> {
        let tags = self.tags(slot);
        if tags & QUEUE_PRESSURE != 0 {
            Some(Missing::QueuePressure)
        } else if tags & CAPTURE_PRESSURE != 0 {
            Some(Missing::ConversionPressure)
        } else {
            None
        }
    }

    pub(super) fn late(&self, slot: u64) -> bool {
        self.tags(slot) & CHANGED_LATE != 0
    }

    fn mark(&self, slot: u64, tag: u64) {
        let Some(sequence) = slot.checked_add(1).filter(|&slot| slot <= (u64::MAX >> TAG_BITS)) else { return };
        let cell = self.cell(slot);
        let old = cell.get();
        let previous = old >> TAG_BITS;
        if previous == sequence {
            cell.set(old | tag);
        } else if previous < sequence {
            cell.set((sequence << TAG_BITS) | tag);
        }
    }

    fn tags(&self, slot: u64) -> u64 {
        let current = self.cell(slot).get();
        if Some(current >> TAG_BITS) == slot.checked_add(1) { current & TAG_MASK } else { 0 }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub metadata: &'a FrameMetadata,
    pub change: Option<f64>,
    pub repeated: bool,
}

pub(super) use crate::package::metadata::MissingVideoSlot as Missing;

/// One frames journal row. Its `recv_t_us` is `receipt` (§6.5): the capture
/// receipt of a newly selected frame, otherwise an ordering receipt.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Row {
    pub monitor: MonitorId,
    pub slot: u64,
    pub pts_us: SessionTimeUs,
    pub slot_decided_t_us: SessionTimeUs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_grace_us: Option<u64>,
    /// When the worker published the resolved row to its frames lane.
    pub published_t_us: Option<SessionTimeUs>,
    pub admission_epoch: AdmissionEpoch,
    pub encoded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Missing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<SegmentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_in_segment: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pts_100ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_100ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obs_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<FrameId>,
    /// Immutable capture provenance, also kept when a video slot repeats a picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_generation: Option<ApprovalGeneration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_source: Option<SelectedSourceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_uncertainty_us: Option<UncertaintyUs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_t_us: Option<SessionTimeUs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_recv_t_us: Option<SessionTimeUs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_version: Option<GeometryEpoch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<crate::capture::frame::MonitorGeometry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late: Option<bool>,
    #[serde(skip)]
    pub(super) coverage: Option<Arc<FrameCoverage>>,
    #[serde(skip)]
    pub(super) withdrawn_for_repair: bool,
    #[serde(skip)]
    pub(super) flush_after: bool,
    #[serde(skip)]
    coverage_end: Option<SessionTimeUs>,
    /// The row's frames receipt, fixed at decision; withdrawal keeps it.
    #[serde(skip)]
    pub(super) receipt: SessionTimeUs,
}

impl Row {
    pub(super) fn pending(
        monitor: MonitorId, epoch: AdmissionEpoch, slot: Slot, decided: SessionTimeUs, receipt: SessionTimeUs,
        source: Option<Source<'_>>, changed_arrived_late: Option<bool>,
    ) -> Self {
        Self {
            monitor, slot: slot.index, pts_us: slot.start, slot_decided_t_us: decided, decision_grace_us: None, published_t_us: None,
            admission_epoch: epoch, encoded: false, reason: None, segment: None,
            frame_in_segment: None, pts_100ns: None, duration_100ns: None,
            obs_id: source.map(|source| source.metadata.id.sequence.0),
            frame_id: source.map(|source| source.metadata.id),
            approval_generation: source.and_then(|source| source.metadata.approval_generation),
            capture_source: source.map(|source| source.metadata.capture_source),
            source_uncertainty_us: source.and_then(|source| source.metadata.source_uncertainty_us),
            source_t_us: source.map(|source| source.metadata.source_t_us),
            capture_recv_t_us: source.map(|source| source.metadata.recv_t_us),
            geometry_version: source.map(|source| source.metadata.geometry.id.epoch),
            geometry: source.map(|source| source.metadata.geometry),
            repeated: source.map(|source| source.repeated),
            change: source.filter(|source| !source.repeated).and_then(|source| source.change),
            late: changed_arrived_late,
            withdrawn_for_repair: false,
            flush_after: false,
            coverage: source.and_then(|source| source.metadata.coverage.clone()), coverage_end: Some(slot.end),
            receipt,
        }
    }

    pub(super) fn limit_coverage(&mut self, end: SessionTimeUs) { self.coverage_end = Some(end); }

    pub(super) fn ordinary_prohibited(&self, policy: &super::context::BanSnapshot) -> std::io::Result<bool> {
        let invalid = || std::io::Error::other("Missing retained video slot provenance");
        let source = self.source_t_us.ok_or_else(invalid)?;
        let capture = super::repair::capture_bounds(source, self.source_uncertainty_us)?;
        let end = self.coverage_end.ok_or_else(invalid)?;
        let display = crate::package::revocation::timeline::Bounds::new(self.pts_us,
            SessionTimeUs(end.0.checked_sub(1).ok_or_else(invalid)?)).ok_or_else(invalid)?;
        Ok(policy.ordinary_prohibited(self.admission_epoch, capture) || policy.ordinary_prohibited(self.admission_epoch, display))
    }

    pub(super) fn revoked(&self) -> bool {
        self.coverage.as_ref().and_then(|coverage| coverage.before()).is_some_and(|before|
            self.coverage_end.is_some_and(|end| end > before) || self.source_t_us.is_some_and(|source| source >= before))
    }

    pub(super) fn miss(&mut self, reason: Missing) {
        self.reason = Some(reason);
    }

    pub(super) fn withdraw(&mut self, reason: Missing) {
        self.miss(reason);
        self.encoded = false;
        self.segment = None;
        self.frame_in_segment = None;
        self.pts_100ns = None;
        self.duration_100ns = None;
        self.obs_id = None;
        self.frame_id = None;
        self.approval_generation = None;
        self.capture_source = None;
        self.source_uncertainty_us = None;
        self.source_t_us = None;
        self.capture_recv_t_us = None;
        self.geometry_version = None;
        self.geometry = None;
        self.repeated = None;
        self.change = None;
        self.late = None;
        self.coverage = None;
    }

    pub(super) fn verified(&mut self, segment: SegmentId, index: u64, pts: i64, duration: i64) {
        self.encoded = true;
        self.reason = None;
        self.segment = Some(segment);
        self.frame_in_segment = Some(index);
        self.pts_100ns = Some(pts);
        self.duration_100ns = Some(duration);
    }
}

fn range() -> ProbeError {
    unavailable("The video slot is outside the recording time range")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_rows_preserve_capture_provenance_across_repeat_and_withdrawal() {
        use crate::capture::frame::{CaptureColor, FrameExtent, MonitorGeometry};
        use crate::protocol::{CaptureEpoch, FrameSequence, GeometryId, PhysicalRect};
        let metadata = FrameMetadata {
            capture_source: crate::package::metadata::SelectedSourceKind::Ordinary,
            id: FrameId { monitor: MonitorId(1), epoch: CaptureEpoch(2), sequence: FrameSequence(3) },
            geometry: MonitorGeometry { id: GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(4) },
                bounds: PhysicalRect::new(0, 0, 8, 6).unwrap(), dpi_x: None, dpi_y: None },
            admission: AdmissionEpoch(5), approval_generation: None, coverage: None,
            source_t_us: SessionTimeUs(75), recv_t_us: SessionTimeUs(90), source_uncertainty_us: Some(UncertaintyUs(2)),
            color: CaptureColor::Sdr, extent: FrameExtent::new(8, 6).unwrap(),
        };
        for kind in [SelectedSourceKind::Ordinary, SelectedSourceKind::Elevated] {
            let metadata = FrameMetadata { capture_source: kind, ..metadata.clone() };
            for (index, repeated) in [(0, false), (1, true)] {
                let start = SessionTimeUs(100 + index as i64 * 100);
                let slot = Slot { index, start, end: SessionTimeUs(start.0 + 100) };
                let mut row = Row::pending(MonitorId(1), metadata.admission, slot, slot.end, slot.end,
                    Some(Source { metadata: &metadata, change: Some(1.0), repeated }), None);
                row.verified(SegmentId(1), index, start.0 * 10, 1000);
                let written = serde_json::to_value(&row).unwrap();
                assert!(written.get("approval_generation").is_none());
                assert_eq!(written["capture_source"], serde_json::to_value(kind).unwrap());
                assert_eq!(written["source_t_us"], 75);
                assert_eq!(written["source_uncertainty_us"], 2);
                assert_eq!(written["capture_recv_t_us"], 90);
                assert_eq!(written["frame_id"], serde_json::to_value(metadata.id).unwrap());
                assert_eq!(written["pts_us"], start.0, "display time does not replace capture time");
                row.withdraw(Missing::ApprovalSuppressed);
                let withdrawn = serde_json::to_value(&row).unwrap();
                for field in ["frame_id", "approval_generation", "capture_source", "source_t_us", "source_uncertainty_us", "capture_recv_t_us"] {
                    assert!(withdrawn.get(field).is_none(), "withdrawn source retained {field}");
                }
            }
        }
    }

    /// 30 fps from 1 000 µs: boundaries 1 000, 34 333, 67 666, 101 000.
    fn timeline() -> Timeline {
        Timeline::new(SessionTimeUs(1_000), 30).ok().expect("a valid timeline")
    }

    fn prefix(timeline: Timeline, cutoff: i64) -> Option<u64> {
        timeline.closed_prefix(SessionTimeUs(cutoff)).ok()
    }

    fn containing(timeline: Timeline, time: i64) -> Option<u64> {
        timeline.containing(SessionTimeUs(time)).ok()
    }

    #[test]
    fn closed_prefix_boundaries() {
        let timeline = timeline();
        assert_eq!(prefix(timeline, 34_333), Some(1));
        assert_eq!(prefix(timeline, 34_334), Some(2));
        assert_eq!(prefix(timeline, 101_000), Some(3));
        assert_eq!(prefix(timeline, 101_001), Some(4));
        assert_eq!(prefix(timeline, 1_000), Some(0));
        assert_eq!(prefix(timeline, i64::MIN), Some(0));
        assert_eq!(containing(timeline, 34_332), Some(0));
        assert_eq!(containing(timeline, 34_333), Some(1));
        assert_eq!(containing(timeline, 1_000), Some(0));
        assert_eq!(containing(timeline, -5), Some(0));

        let later = timeline.with_first(10);
        assert_eq!(later.first(), 10);
        assert_eq!(prefix(later, 1_000), Some(10));
        assert_eq!(prefix(later, 34_333), Some(11));
        assert_eq!(containing(later, -5), Some(10));
        assert_eq!(containing(later, 34_333), Some(11));
        assert_eq!(later.slot(11).ok().map(|slot| (slot.start, slot.end)), Some((SessionTimeUs(34_333), SessionTimeUs(67_666))));
        assert!(later.slot(9).is_err());
        assert!(timeline.slot(u64::MAX).is_err());
        assert!(Timeline::new(SessionTimeUs(0), 0).is_err());

        let slot = timeline.slot(0).ok().expect("slot 0");
        assert_eq!(slot.duration(None).ok(), Some(333_330));
        assert_eq!(slot.duration(Some(SessionTimeUs(1_001))).ok(), Some(10));
        assert_eq!(slot.duration(Some(SessionTimeUs(200_000))).ok(), Some(333_330));
        assert!(slot.duration(Some(SessionTimeUs(1_000))).is_err());
        assert!(slot.duration(Some(SessionTimeUs(500))).is_err());
    }

    #[test]
    fn evidence_ring_tags() {
        let evidence = Evidence::new(4);
        evidence.capture_pressure(1);
        assert_eq!(evidence.pressure(1), Some(Missing::ConversionPressure));
        evidence.queue_pressure(1);
        assert_eq!(evidence.pressure(1), Some(Missing::QueuePressure));
        assert_eq!(evidence.pressure(2), None);
        evidence.changed_late(3);
        assert_eq!(evidence.pressure(3), None);
        assert!(evidence.late(3) && !evidence.late(2));

        // Slot 5 shares slot 1's cell: the stale tags read as none.
        evidence.changed_late(5);
        assert_eq!(evidence.pressure(1), None);
        assert!(evidence.late(5) && !evidence.late(1));
        // An older slot never overwrites a newer one.
        evidence.queue_pressure(1);
        assert_eq!(evidence.pressure(1), None);
        assert_eq!(evidence.pressure(5), None);
        assert!(evidence.late(5));
    }
}
