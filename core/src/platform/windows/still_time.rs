//! Capture-owner selectors. Every comparison uses an actual capture's source time.

use crate::{
    capture::frame::FrameMetadata,
    config::DeviceCalibration,
    protocol::{AdmissionEpoch, CaptureEpoch, GeometryId, RecordTime, SessionTimeUs},
};

use super::native::{NativeFrame, FrameHistory};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Interval {
    pub geometry: GeometryId,
    pub capture: CaptureEpoch,
    pub admission: AdmissionEpoch,
    pub elevated: bool,
}

impl Interval {
    pub fn contains(self, frame: &FrameMetadata) -> bool {
        frame.geometry.id == self.geometry && frame.id.epoch == self.capture
            && frame.admission == self.admission
            && (frame.capture_source == crate::package::metadata::SelectedSourceKind::Elevated) == self.elevated
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Missing {
    HistoryLost,
    UnknownRefresh,
    OutsideTimeline,
    NoEligibleFrame,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(super) struct Adjustment {
    pub boundary: SessionTimeUs,
    pub measured_delay_us: Option<u64>,
    pub uncertainty: Option<crate::protocol::UnavailableReason>,
    pub calibration_revision: Option<u16>,
}

impl Adjustment {
    pub fn provider(boundary: SessionTimeUs) -> Self {
        Self { boundary, measured_delay_us: None, uncertainty: None, calibration_revision: None }
    }

    /// CLK-2 leaves source_t_us empty for coarse Windows message ticks.
    /// IMG-2 corrects the receipt only in the absence of a provider time.
    pub fn for_event(time: RecordTime, calibration: impl FnOnce() -> Option<DeviceCalibration>) -> Result<Self, Missing> {
        if let Some(boundary) = time.source_t_us {
            return Ok(Self::provider(boundary));
        }
        Self::from_receipt(time.recv_t_us, calibration())
    }

    pub fn from_receipt(receipt: SessionTimeUs, calibration: Option<DeviceCalibration>) -> Result<Self, Missing> {
        match calibration {
            Some(calibration) => {
                let delay = calibration.receipt_delay_p999_us.0;
                let boundary = i128::from(receipt.0) - i128::from(delay);
                let boundary = i64::try_from(boundary).map_err(|_| Missing::OutsideTimeline)?;
                Ok(Self { boundary: SessionTimeUs(boundary), measured_delay_us: Some(delay), uncertainty: None,
                    calibration_revision: Some(calibration.calibration_revision.get()) })
            }
            None => Ok(Self { boundary: receipt, measured_delay_us: None, uncertainty: Some(crate::protocol::UnavailableReason::MissingCalibration), calibration_revision: None }),
        }
    }

    fn seen_boundary(self, refresh: (u32, u32)) -> Result<SessionTimeUs, Missing> {
        let (numerator, denominator) = refresh;
        if numerator == 0 || denominator == 0 {
            return Err(Missing::UnknownRefresh);
        }
        // Integer source stamps at or before the exact fractional boundary
        // are also at or before its floor.
        let period = (1_000_000 * u64::from(denominator)).div_ceil(u64::from(numerator));
        self.boundary.0.checked_sub(period as i64).map(SessionTimeUs).ok_or(Missing::OutsideTimeline)
    }
}

pub(super) struct BeforeSeen<T> {
    pub before: Result<T, Missing>,
    pub seen: Result<T, Missing>,
}

// Keep timeline matching independent of pixel storage. The position is used
// immediately against the same immutably borrowed history.
fn matching_position<'a>(
    mut records: impl Iterator<Item = (usize, &'a FrameMetadata)>,
    eligible: impl Fn(&FrameMetadata) -> bool,
) -> Option<usize> {
    records.find(|(_, frame)| eligible(frame))
        .map(|(position, _)| position)
}

impl FrameHistory {
    fn timeline(&self) -> impl DoubleEndedIterator<Item = (usize, &FrameMetadata)> {
        self.records.iter().map(|frame| frame.metadata.as_ref()).enumerate()
    }

    pub fn first_matching(&self, eligible: impl Fn(&FrameMetadata) -> bool) -> Option<&NativeFrame> {
        matching_position(self.timeline(), eligible).map(|i| &self.records[i])
    }

    pub fn last_matching(&self, eligible: impl Fn(&FrameMetadata) -> bool) -> Option<&NativeFrame> {
        matching_position(self.timeline().rev(), eligible).map(|i| &self.records[i])
    }
}

/// Iterate newest first. Payload loss does not change the selected source.
pub(super) fn preceding_records<'a, T: Copy>(
    newest_first: impl Iterator<Item = (T, &'a FrameMetadata)>, compacted: bool,
    interval: Interval, adjustment: Adjustment, refresh: (u32, u32),
) -> BeforeSeen<T> {
    let seen_boundary = adjustment.seen_boundary(refresh);
    let mut before = None;
    let mut seen = None;
    for (record, frame) in newest_first {
        if !interval.contains(frame) { continue; }
        if before.is_none() && frame.source_t_us < adjustment.boundary {
            before = Some(record);
        }
        if seen.is_none() && seen_boundary.is_ok_and(|at| frame.source_t_us <= at) {
            seen = Some(record);
        }
        if before.is_some() && (seen.is_some() || seen_boundary.is_err()) { break; }
    }
    let missing = if compacted { Missing::HistoryLost } else { Missing::NoEligibleFrame };
    BeforeSeen { before: before.ok_or(missing), seen: seen_boundary.and_then(|_| seen.ok_or(missing)) }
}

pub(super) fn inside_window(frame: &FrameMetadata, window: crate::package::revocation::timeline::Bounds) -> bool {
    let (_, bounds) = frame.retained_source();
    bounds.earliest >= window.earliest && bounds.latest <= window.latest
}

pub(super) fn preceding_in_window(
    history: &FrameHistory, interval: Interval, adjustment: Adjustment, refresh: (u32, u32),
    window: Option<crate::package::revocation::timeline::Bounds>,
) -> BeforeSeen<&NativeFrame> {
    let Some(window) = window else { return preceding(history, interval, adjustment, refresh); };
    let eligible = history.records.iter().rev().filter(|frame| inside_window(&frame.metadata, window)
        && frame.metadata.retained_source().1.latest < adjustment.boundary);
    preceding_records(eligible.map(|frame| (frame, frame.metadata.as_ref())),
        history.last_evicted.is_some(), interval, adjustment, refresh)
}

pub(super) fn preceding(
    history: &FrameHistory, interval: Interval, adjustment: Adjustment, refresh: (u32, u32),
) -> BeforeSeen<&NativeFrame> {
    let pair = preceding_records(history.records.iter().rev().map(|frame| (frame, frame.metadata.as_ref())),
        history.last_evicted.is_some(), interval, adjustment, refresh);
    #[cfg(feature = "dev-log")]
    {
        trace_selection(history, interval, "before", &|at| at < adjustment.boundary,
            pair.before.ok(), pair.before.err());
        if let Ok(boundary) = adjustment.seen_boundary(refresh) {
            trace_selection(history, interval, "seen", &|at| at <= boundary, pair.seen.ok(), pair.seen.err());
        }
    }
    pair
}

/// No provisional frame/event identity or private source time is emitted.
/// Counts are independent (a record can fail more than one eligibility check).
#[cfg(feature = "dev-log")]
fn trace_selection(history: &FrameHistory, interval: Interval, selector: &str,
    eligible: &dyn Fn(SessionTimeUs) -> bool, selected: Option<&NativeFrame>, missing: Option<Missing>) {
    let records = &history.records;
    let mut rejected = [0usize; 5];
    let mut same_interval = 0;
    let mut same_time = 0;
    for frame in records {
        let m = &frame.metadata;
        let checks = [m.geometry.id == interval.geometry, m.id.epoch == interval.capture,
            m.admission == interval.admission,
            (m.capture_source == crate::package::metadata::SelectedSourceKind::Elevated) == interval.elevated, eligible(m.source_t_us)];
        for (count, check) in rejected.iter_mut().zip(checks) { *count += usize::from(!check); }
        same_interval += usize::from(interval.contains(m));
        same_time += usize::from(eligible(m.source_t_us));
    }
    let evicted = history.last_evicted.as_ref();
    crate::devlog::devlog!("still_selection",
        "selector={} result={:?} selection_performed={} candidate={} records={} metadata_compactions={} interval_matches={} time_matches={} reject_geometry={} reject_capture={} reject_admission={} reject_source={} reject_time={} prior_metadata_eviction={} evicted_matches_interval={} evicted_matches_time={} history_lost_is_conservative={}",
        selector, missing, selector != "next", selected.is_some(), records.len(), history.metadata_compactions,
        same_interval, same_time, rejected[0], rejected[1], rejected[2], rejected[3], rejected[4],
        evicted.is_some(), evicted.is_some_and(|m| interval.contains(m)),
        evicted.is_some_and(|m| eligible(m.source_t_us)), matches!(missing, Some(Missing::HistoryLost)) && selected.is_none());
}

pub(super) fn next(
    history: &FrameHistory, interval: Interval, end: SessionTimeUs,
) -> Result<Option<&NativeFrame>, Missing> {
    if history.last_evicted.as_ref().is_some_and(|frame| frame.source_t_us > end) {
        #[cfg(feature = "dev-log")]
        trace_selection(history, interval, "next", &|at| at > end, None, Some(Missing::HistoryLost));
        return Err(Missing::HistoryLost);
    }
    Ok(history.first_matching(|frame| interval.contains(frame) && frame.source_t_us > end))
}

pub(super) fn latest(history: &FrameHistory, interval: Interval, cutoff: SessionTimeUs) -> Option<&NativeFrame> {
    history.last_matching(|frame| interval.contains(frame) && frame.source_t_us < cutoff)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use crate::protocol::{DeviceId, UncertaintyUs, UnavailableReason};

    use super::*;

    fn calibration(delay: u64) -> Option<DeviceCalibration> {
        Some(DeviceCalibration {
            device: DeviceId(1), receipt_delay_p999_us: UncertaintyUs(delay), calibration_revision: NonZeroU16::new(3).expect("nonzero"),
        })
    }

    #[test]
    fn preceding_metadata_respects_both_exact_boundaries() {
        let sample = super::super::readback::fixture_pixels(1);
        let mut metadata = sample.metadata.clone();
        let interval = Interval { geometry: metadata.geometry.id, capture: metadata.id.epoch,
            admission: metadata.admission, elevated: false };
        let mut records = Vec::new();
        for time in [80_000, 90_000, 99_999, 100_000] {
            metadata.source_t_us = SessionTimeUs(time);
            records.push(metadata.clone());
        }
        let event = RecordTime { recv_t_us: SessionTimeUs(110_000), source_t_us: Some(SessionTimeUs(100_000)),
            source_uncertainty_us: None, coarse: None };
        let adjustment = Adjustment::for_event(event, || calibration(12_000)).unwrap();
        let pair = preceding_records(records.iter().rev().map(|m| (m.source_t_us, m)),
            false, interval, adjustment, (100, 1));
        assert_eq!(pair.before.unwrap(), SessionTimeUs(99_999));
        assert_eq!(pair.seen.unwrap(), SessionTimeUs(90_000));
        let pair = preceding_records(records.iter().rev().map(|m| (m.source_t_us, m)),
            false, interval, adjustment, (0, 0));
        assert_eq!(pair.before.unwrap(), SessionTimeUs(99_999));
        assert!(matches!(pair.seen, Err(Missing::UnknownRefresh)));
    }

    #[test]
    fn repeated_source_uses_the_same_adjustment_across_refresh_changes() {
        let sample = super::super::readback::fixture_pixels(1);
        let mut frame = sample.metadata.clone();
        let interval = Interval { geometry: frame.geometry.id, capture: frame.id.epoch,
            admission: frame.admission, elevated: false };
        frame.source_t_us = SessionTimeUs(90_000);
        let time = RecordTime { recv_t_us: SessionTimeUs(102_500), source_t_us: None,
            source_uncertainty_us: None, coarse: None };
        let adjustment = Adjustment::for_event(time, || calibration(2_500)).unwrap();
        let choose = |hz, scope| preceding_records([(2, &frame), (1, &frame)].into_iter(),
            false, scope, adjustment, (hz, 1));
        let slow = choose(60, interval);
        assert_eq!(slow.before.unwrap(), 2);
        assert!(matches!(slow.seen, Err(Missing::NoEligibleFrame)));
        let fast = choose(100, interval);
        assert_eq!(fast.before.unwrap(), 2);
        assert_eq!(fast.seen.unwrap(), 2);
        let switched = choose(100, Interval { elevated: true, ..interval });
        assert!(matches!(switched.before, Err(Missing::NoEligibleFrame)));
        assert!(matches!(switched.seen, Err(Missing::NoEligibleFrame)));
    }

    #[test]
    fn adjustment_boundaries() {
        let event = RecordTime { recv_t_us: SessionTimeUs(10_000), source_t_us: Some(SessionTimeUs(8_000)),
            source_uncertainty_us: None, coarse: None };
        let precise = Adjustment::for_event(event, || panic!("source time requires no receipt calibration")).unwrap();
        assert_eq!(precise.boundary, SessionTimeUs(8_000));
        assert_eq!((precise.measured_delay_us, precise.calibration_revision), (None, None));
        assert!(precise.uncertainty.is_none());
        let fallback = RecordTime { source_t_us: None,
            coarse: Some(crate::protocol::CoarseTime::windows_message(crate::protocol::MessageTickMs(12))), ..event };
        let adjusted = Adjustment::for_event(fallback, || calibration(2_500)).expect("an adjustment");
        assert_eq!(adjusted.boundary, SessionTimeUs(7_500));
        assert_eq!((adjusted.measured_delay_us, adjusted.calibration_revision), (Some(2_500), Some(3)));
        assert!(adjusted.uncertainty.is_none());
        let uncalibrated = Adjustment::for_event(fallback, || None).expect("an adjustment");
        assert_eq!(uncalibrated.boundary, SessionTimeUs(10_000));
        assert!(matches!(uncalibrated.uncertainty, Some(UnavailableReason::MissingCalibration)));
        assert!(matches!(Adjustment::from_receipt(SessionTimeUs(i64::MIN), calibration(1)), Err(Missing::OutsideTimeline)));

        // 1001/60000 s is 16 683.3 µs; the period rounds up.
        let seen = Adjustment::from_receipt(SessionTimeUs(100_000), None).expect("an adjustment");
        assert_eq!(seen.seen_boundary((60_000, 1_001)).ok(), Some(SessionTimeUs(100_000 - 16_684)));
        assert_eq!(seen.seen_boundary((60, 1)).ok(), Some(SessionTimeUs(100_000 - 16_667)));
        assert!(matches!(seen.seen_boundary((0, 1)), Err(Missing::UnknownRefresh)));
        assert!(matches!(seen.seen_boundary((60, 0)), Err(Missing::UnknownRefresh)));
        let early = Adjustment::from_receipt(SessionTimeUs(i64::MIN + 100), None).expect("an adjustment");
        assert!(matches!(early.seen_boundary((60, 1)), Err(Missing::OutsideTimeline)));
    }
}
