//! An integer encoding timeline tied to one admission epoch.

use std::cell::Cell;

use serde::Serialize;

use crate::{
    capture::frame::{ApprovalGeneration, FrameMetadata},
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

    pub(super) fn fps(self) -> u32 { self.fps }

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
const CHANGED_LATE: u64 = 4;
const TAG_BITS: u32 = 4;
const TAG_MASK: u64 = (1 << TAG_BITS) - 1;

#[derive(Clone, Copy)]
pub(super) enum CaptureMark { Conversion, Changed }

pub(super) struct TimedMark {
    epoch: AdmissionEpoch,
    time: SessionTimeUs,
    kind: CaptureMark,
}

impl CaptureMark {
    pub(super) fn send(self, sender: &super::pipeline::channel::Sender<TimedMark>, epoch: AdmissionEpoch,
        time: SessionTimeUs) {
        let mark = TimedMark { epoch, time, kind: self };
        sender.send(mark);
    }
}

pub(super) struct CaptureMarks {
    pub receive: super::pipeline::channel::Receiver<TimedMark>,
    pub future: Option<TimedMark>,
}

impl CaptureMarks {
    pub(super) fn apply(&mut self, epoch: AdmissionEpoch, timeline: Timeline, evidence: &Evidence) -> Result<(), ProbeError> {
        self.apply_before(epoch, timeline, evidence, None)
    }

    pub(super) fn apply_before(&mut self, epoch: AdmissionEpoch, timeline: Timeline, evidence: &Evidence,
        until: Option<SessionTimeUs>) -> Result<(), ProbeError> {
        let start = timeline.slot(timeline.first())?.start;
        for _ in 0..evidence.slots() {
            let Some(mark) = self.future.take().or_else(|| self.receive.try_recv().ok()) else { break };
            if mark.epoch > epoch || (mark.epoch == epoch && until.is_some_and(|at| mark.time >= at)) {
                self.future = Some(mark);
                break;
            }
            if mark.epoch == epoch && mark.time >= start {
                let slot = timeline.containing(mark.time)?;
                match mark.kind {
                    CaptureMark::Conversion => evidence.capture_pressure(slot),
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

    pub(super) fn changed_late(&self, slot: u64) {
        self.mark(slot, CHANGED_LATE);
    }

    pub(super) fn pressure(&self, slot: u64) -> Option<Missing> {
        (self.tags(slot) & CAPTURE_PRESSURE != 0).then_some(Missing::ConversionPressure)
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
    pub(super) withdrawn_for_repair: bool,
    // A display restriction can affect only one repeat of a source.
    #[serde(skip)]
    pub(super) prohibited_use: bool,
    #[serde(skip)]
    pub(super) flush_after: bool,
    #[serde(skip)]
    coverage: Option<(i64, i64)>,
    /// The row's frames receipt, fixed at decision; withdrawal keeps it.
    #[serde(skip)]
    pub(super) receipt: SessionTimeUs,
}

fn guarded(policy: &super::context::BanSnapshot, epoch: AdmissionEpoch, start: i64, end: i64) -> std::io::Result<bool> {
    let span = super::repair::display_span(start, end, super::repair::REPAIR_GUARD_100NS)?;
    Ok(policy.prohibited(epoch, crate::package::revocation::timeline::Bounds {
        earliest: span.start, latest: SessionTimeUs(span.end.0 - 1),
    }))
}

pub(super) fn display_prohibited(policy: &super::context::BanSnapshot, epoch: AdmissionEpoch,
    start: SessionTimeUs, end: SessionTimeUs) -> std::io::Result<bool> {
    let invalid = || std::io::Error::other("Invalid video display timestamp");
    guarded(policy, epoch, start.0.checked_mul(10).ok_or_else(invalid)?, end.0.checked_mul(10).ok_or_else(invalid)?)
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
            withdrawn_for_repair: false, prohibited_use: false,
            flush_after: false,
            coverage: slot.start.0.checked_mul(10).zip(slot.end.0.checked_mul(10)),
            receipt,
        }
    }

    pub(super) fn limit_coverage(&mut self, end: SessionTimeUs) {
        self.coverage = self.pts_us.0.checked_mul(10).zip(end.0.checked_mul(10));
    }

    pub(super) fn prohibited(&self, policy: &super::context::BanSnapshot) -> std::io::Result<bool> {
        let invalid = || std::io::Error::other("Missing retained video slot provenance");
        let source = self.source_t_us.ok_or_else(invalid)?;
        let capture = super::repair::capture_bounds(source, self.source_uncertainty_us)?;
        let (start, end) = self.coverage.ok_or_else(invalid)?;
        Ok(policy.prohibited(self.admission_epoch, capture)
            || guarded(policy, self.admission_epoch, start, end)?)
    }

    pub(super) fn container_timing(&mut self, origin: SessionTimeUs, pts: i64, duration: i64) -> std::io::Result<()> {
        let start = origin.0.checked_mul(10).and_then(|base| base.checked_add(pts));
        self.coverage = start.zip(start.and_then(|at| at.checked_add(duration)));
        self.coverage.ok_or_else(|| std::io::Error::other("Invalid MP4 display interval"))?;
        self.pts_100ns = Some(pts);
        self.duration_100ns = Some(duration);
        Ok(())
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
    }

    pub(super) fn set_duration(&mut self, duration: i64) {
        let start = self.pts_us.0.checked_mul(10);
        self.coverage = start.zip(start.and_then(|at| at.checked_add(duration)));
    }

    pub(super) fn verified(&mut self, segment: SegmentId, index: u64, pts: i64, duration: i64) {
        self.set_duration(duration);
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
            admission: AdmissionEpoch(5), approval_generation: None,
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
                let policy = super::super::context::FramePolicy::default();
                policy.foreground_unavailable_at(Some(SessionTimeUs(1201)));
                assert_eq!(row.prohibited(&policy.fixture_bans()).unwrap(), repeated);
                let mut shifted = row.clone();
                shifted.container_timing(SessionTimeUs(100), 1, 1000).unwrap();
                assert!(!shifted.prohibited(&policy.fixture_bans()).unwrap());
                shifted.container_timing(SessionTimeUs(100), 10, 1000).unwrap();
                assert!(shifted.prohibited(&policy.fixture_bans()).unwrap());
                assert_eq!(shifted.source_t_us, row.source_t_us);
                let written = serde_json::to_value(&row).unwrap();
                assert!(written.get("approval_generation").is_none());
                assert_eq!(written["capture_source"], serde_json::to_value(kind).unwrap());
                assert_eq!(written["source_t_us"], 75);
                assert_eq!(written["source_uncertainty_us"], 2);
                assert_eq!(written["capture_recv_t_us"], 90);
                assert_eq!(row.receipt, slot.end);
                assert_eq!(written["slot_decided_t_us"], slot.end.0);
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
    #[ignore = "R17 software transition with markers across the FPS boundary"]
    fn r17_mf_epochs_software_marks() {
        let old = Timeline::new(SessionTimeUs(0), 30).ok().unwrap();
        let at = old.slot(8).ok().unwrap().start;
        let new = Timeline::new(at, 15).ok().unwrap().with_first(8);
        let (send, receive) = super::super::pipeline::channel::channel(Default::default());
        let mut marks = CaptureMarks { receive, future: None };
        let evidence = Evidence::new(16);
        let epoch = AdmissionEpoch(1);
        CaptureMark::Conversion.send(&send, epoch, SessionTimeUs(at.0 - 1));
        CaptureMark::Changed.send(&send, epoch, SessionTimeUs(at.0 + 40_000));
        marks.apply_before(epoch, old, &evidence, Some(at)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(evidence.pressure(7), Some(Missing::ConversionPressure));
        assert!(marks.future.is_some());
        marks.apply(epoch, new, &evidence).unwrap_or_else(|e| panic!("{e}"));
        assert!(evidence.late(8) && !evidence.late(9));
        assert_eq!(new.slot(8).ok().unwrap().start, old.slot(7).ok().unwrap().end);
        assert_eq!(new.slot(23).ok().unwrap().start.0, at.0 + 1_000_000);
    }

    #[test]
    fn timed_marks_retain_source_time_and_epoch_until_video_maps_the_slot() {
        let (send, receive) = super::super::pipeline::channel::channel(Default::default());
        let mut marks = CaptureMarks { receive, future: None };
        let evidence = Evidence::new(4);
        CaptureMark::Conversion.send(&send, AdmissionEpoch(1), SessionTimeUs(34_333));
        CaptureMark::Changed.send(&send, AdmissionEpoch(2), SessionTimeUs(67_666));
        drop(send);
        assert!(marks.apply(AdmissionEpoch(1), timeline(), &evidence).is_ok());
        assert_eq!(evidence.pressure(1), Some(Missing::ConversionPressure));
        assert!(!evidence.late(2));
        assert!(marks.apply(AdmissionEpoch(2), timeline(), &evidence).is_ok());
        assert!(evidence.late(2));
        assert!(marks.future.is_none());
    }

    #[test]
    fn evidence_ring_tags() {
        let evidence = Evidence::new(4);
        evidence.capture_pressure(1);
        assert_eq!(evidence.pressure(1), Some(Missing::ConversionPressure));
        evidence.changed_late(1);
        assert!(evidence.late(1));
        assert_eq!(evidence.pressure(1), Some(Missing::ConversionPressure));
        assert_eq!(evidence.pressure(2), None);
        evidence.changed_late(3);
        assert_eq!(evidence.pressure(3), None);
        assert!(evidence.late(3) && !evidence.late(2));

        // Slot 5 shares slot 1's cell: the stale tags read as none.
        evidence.changed_late(5);
        assert_eq!(evidence.pressure(1), None);
        assert!(evidence.late(5) && !evidence.late(1));
        // An older slot never overwrites a newer one.
        evidence.capture_pressure(1);
        assert_eq!(evidence.pressure(1), None);
        assert_eq!(evidence.pressure(5), None);
        assert!(evidence.late(5));
    }
}
