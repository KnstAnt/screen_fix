//! The only Windows clock reads used by the recording lifecycle.

use std::{num::NonZeroU64, time::Duration};

use windows::Win32::System::{
    Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    SystemInformation::{GetSystemTimePreciseAsFileTime, GetTickCount64},
};

use crate::protocol::{ClockOrigin, CoarseTime, MessageTickAnchor, QpcFrequency, QpcTick, SessionTimeUs, UtcAnchor};

use super::{ProbeError, stage, unavailable};

pub(crate) fn frequency() -> Result<QpcFrequency, ProbeError> {
    let mut value = 0;
    stage(unsafe { QueryPerformanceFrequency(&mut value) }, "Read the QPC frequency")?;
    u64::try_from(value).ok().and_then(NonZeroU64::new).map(QpcFrequency)
        .ok_or_else(|| unavailable("Invalid QPC frequency"))
}

pub(crate) fn qpc() -> Result<QpcTick, ProbeError> {
    let mut value = 0;
    stage(unsafe { QueryPerformanceCounter(&mut value) }, "Read the QPC counter")?;
    Ok(QpcTick(value))
}

pub(crate) fn utc_anchor() -> Result<UtcAnchor, ProbeError> {
    let before = qpc()?;
    let utc = unsafe { GetSystemTimePreciseAsFileTime() };
    let (qpc, qpc_bracket_ticks) = before.bracket(qpc()?)
        .map_err(|_| unavailable("QPC moved backward across a UTC sample"))?;
    let utc_filetime_100ns = (u64::from(utc.dwHighDateTime) << 32) | u64::from(utc.dwLowDateTime);
    Ok(UtcAnchor { qpc, utc_filetime_100ns, qpc_bracket_ticks })
}

pub(super) fn uptime_ms() -> u64 {
    unsafe { GetTickCount64() }
}

pub(crate) fn message_tick_anchor() -> Result<MessageTickAnchor, ProbeError> {
    let before = qpc()?;
    let tick64_ms = uptime_ms();
    let (qpc, qpc_bracket_ticks) = before.bracket(qpc()?)
        .map_err(|_| unavailable("QPC moved backward across a message tick sample"))?;
    Ok(MessageTickAnchor { qpc, tick64_ms, qpc_bracket_ticks })
}

pub(super) fn message_tick_interval(
    anchor: MessageTickAnchor, frequency: QpcFrequency, coarse: CoarseTime,
) -> Option<(QpcTick, QpcTick)> {
    let delta = anchor.tick_delta_ms(coarse.tick_ms)?;
    let uncertainty = frequency.ticks_ceil(Duration::from_micros(coarse.uncertainty_us.0))?;
    let frequency = i128::from(frequency.0.get());
    let center = i128::from(anchor.qpc.0) + (i128::from(delta) * frequency).div_euclid(1000);
    let radius = i128::from(uncertainty) + i128::from(anchor.qpc_bracket_ticks) + 1;
    Some((QpcTick(i64::try_from(center - radius).ok()?), QpcTick(i64::try_from(center + radius).ok()?)))
}

pub(super) struct MessageTickEstimate {
    center_us: i128,
    uncertainty_us: i128,
    bracket_us: i128,
}

impl MessageTickEstimate {
    pub(super) fn predates(&self, boundary: SessionTimeUs) -> bool {
        self.center_us + self.uncertainty_us + self.bracket_us < i128::from(boundary.0)
    }

    pub(super) fn is_late(&self, received: SessionTimeUs) -> bool {
        i128::from(received.0) - self.center_us > 2 * self.uncertainty_us + self.bracket_us
    }

    /// Whether the earliest time the tick can denote is at or after `start`.
    pub(super) fn not_before(&self, start: SessionTimeUs) -> bool {
        self.center_us - self.uncertainty_us - self.bracket_us >= i128::from(start.0)
    }
}

pub(super) fn message_tick_estimate(
    origin: ClockOrigin, anchor: Option<MessageTickAnchor>, coarse: CoarseTime,
) -> Option<MessageTickEstimate> {
    let anchor = anchor?;
    let center_us = i128::from(anchor.coarse_estimate(origin, coarse.tick_ms).ok()?.0);
    let bracket_us = origin.qpc_frequency.ticks_to_us_ceil(anchor.qpc_bracket_ticks);
    Some(MessageTickEstimate { center_us, uncertainty_us: i128::from(coarse.uncertainty_us.0), bracket_us })
}

#[cfg(test)]
mod tests {
    use crate::protocol::MessageTickMs;

    use super::*;

    /// A tick at the anchor of a 10 MHz clock: center 1 000 000 µs,
    /// uncertainty 16 000 µs and a 10-tick bracket of 1 µs.
    fn estimate() -> MessageTickEstimate {
        let origin = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(10_000_000).expect("nonzero")) };
        let anchor = MessageTickAnchor { qpc: QpcTick(10_000_000), tick64_ms: 1_000, qpc_bracket_ticks: 10 };
        message_tick_estimate(origin, Some(anchor), CoarseTime::windows_message(MessageTickMs(1_000))).expect("an estimate")
    }

    #[test]
    fn r17_winevent_anchor_comparison() {
        // Observed lower bounds and saved sources (us). Reconstruct synthetic
        // anchors, since the archive does not contain the original QPC brackets.
        let clock = ClockOrigin { origin_qpc: QpcTick(0),
            qpc_frequency: QpcFrequency(NonZeroU64::new(10_000_000).unwrap()) };
        for (seq, tick, callback, policy_lo, opening_lo, source) in [
            (344, 13465609u32, 10987764i64, 10971903i64, 10963591i64, 10939649i64),
            (650, 13476359, 21724800, 21708849, 21716728, 21689588),
            (773, 13480187, 25562963, 25547113, 25541712, 25522889),
            (967, 13486656, 32020787, 32005162, 32011492, 31989522),
        ] {
            let coarse = CoarseTime::windows_message(MessageTickMs(tick));
            let anchor = |lo: i64, lag_ms: u32| MessageTickAnchor {
                qpc: QpcTick((lo + 16_000 - i64::from(lag_ms) * 1000) * 10 + 1),
                tick64_ms: u64::from(tick - lag_ms), qpc_bracket_ticks: 0,
            };
            let project = |a| {
                let (lo, hi) = message_tick_interval(a, clock.qpc_frequency, coarse).unwrap();
                (clock.time(lo).unwrap().0, clock.time(hi.min(QpcTick(callback * 10))).unwrap().0)
            };
            let policy = project(anchor(policy_lo, 0));
            let opening = project(anchor(opening_lo, 500));
            assert_eq!(policy, (policy_lo, callback));
            assert_eq!(opening, (opening_lo, callback));
            assert!(source < policy.0 && source < opening.0);
            let probe = policy.0.min(opening.0);
            assert_ne!(probe < policy.0, probe < opening.0);
            eprintln!("PERF_LAST phase=winevent_anchor seq={seq} delta_us={} saved_before_both=true probe_us={probe}",
                opening.0 - policy.0);
        }
        let a = MessageTickAnchor { qpc: QpcTick(1_000_000), tick64_ms: (1u64 << 32) + 2, qpc_bracket_ticks: 3 };
        let project = |tick| message_tick_interval(a, clock.qpc_frequency, CoarseTime::windows_message(MessageTickMs(tick)));
        assert_eq!(project(u32::MAX), Some((QpcTick(809_996), QpcTick(1_130_004))));
        assert_eq!(project(0x8000_0002), None);
    }

    #[test]
    fn estimate_boundaries() {
        let estimate = estimate();
        // The latest time the tick can denote is 1 016 001.
        assert!(!estimate.predates(SessionTimeUs(1_016_001)));
        assert!(estimate.predates(SessionTimeUs(1_016_002)));
        // The earliest time the tick can denote is 983 999.
        assert!(estimate.not_before(SessionTimeUs(983_999)));
        assert!(!estimate.not_before(SessionTimeUs(984_000)));
        // Late beyond twice the uncertainty plus the bracket after the center.
        assert!(!estimate.is_late(SessionTimeUs(1_032_001)));
        assert!(estimate.is_late(SessionTimeUs(1_032_002)));

        let origin = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::MIN) };
        let coarse = CoarseTime::windows_message(MessageTickMs(0x8000_0000));
        assert!(message_tick_estimate(origin, None, coarse).is_none());
        let anchor = MessageTickAnchor { qpc: QpcTick(0), tick64_ms: 0, qpc_bracket_ticks: 0 };
        assert!(message_tick_estimate(origin, Some(anchor), coarse).is_none(), "half a wrap is ambiguous");
    }
}
