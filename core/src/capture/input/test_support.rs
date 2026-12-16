//! Test builders for collected input records and the rows built from them.

use std::sync::Arc;

use crate::protocol::{
    AdmissionEpoch, DeviceId, Evidence, MessageTickMs, PhysicalPoint, QpcTick, RecordTime, RequestId, SessionTimeUs, SourceSequence,
    UnavailableReason,
    ipc::{CollectedInput, HookKey, HookPointer, InputSample, RawKey, RawPointer, Receipt},
};

use super::{CorrelatedInput, Correlation, HeldInput, NormalizedInput, PendingInput, PhysicalHeld, normalize};

/// The device of every raw record built here.
pub(super) const DEVICE: DeviceId = DeviceId(1);

pub(crate) fn raw_key(virtual_key: u16, make_code: u16, flags: u16) -> InputSample {
    InputSample::RawKey(RawKey { device: Some(DEVICE), make_code, virtual_key, flags, message: 0, extra_information: 0 })
}

pub(crate) fn hook_key(virtual_key: u32, scan_code: u32, flags: u32) -> InputSample {
    InputSample::HookKey(HookKey { virtual_key, scan_code, flags, message: 0, extra_information: 0 })
}

/// A raw pointer packet of `DEVICE` without flags or motion.
pub(crate) fn raw_pointer() -> RawPointer {
    RawPointer { device: Some(DEVICE), move_flags: 0, button_flags: 0, button_data: 0, raw_buttons: 0, x: 0, y: 0, extra_information: 0 }
}

pub(crate) fn hook_pointer(message: u32, mouse_data: u32) -> InputSample {
    InputSample::HookPointer(HookPointer {
        point: PhysicalPoint { x: 0, y: 0 }, mouse_data, flags: 0, message, extra_information: 0,
    })
}

/// A record received at `at_us` (also its QPC) with an optional message tick.
pub(crate) fn collected(sample: InputSample, at_us: i64, tick: Option<u32>) -> CollectedInput {
    CollectedInput {
        receipt: Receipt { sequence: SourceSequence(0), qpc: QpcTick(at_us), message_tick_ms: tick.map(MessageTickMs) },
        foreground_at_receipt: None, position_at_receipt: None, swapped_buttons: None, absolute_desktop: None, sample,
    }
}

pub(super) fn time(at_us: i64) -> RecordTime {
    RecordTime { recv_t_us: SessionTimeUs(at_us), source_t_us: None, source_uncertainty_us: None, coarse: None }
}

/// The first part of `packet` as a pending record received at its QPC.
pub(crate) fn pending(packet: CollectedInput) -> PendingInput {
    let action = normalize::parts(&packet, |_| None)[0].expect("a normalized part");
    PendingInput {
        id: RequestId(1), admission: AdmissionEpoch(1), time: time(packet.receipt.qpc.0), tick_anchor: None,
        packet: Arc::new(packet), part: 0, action, monitor: Evidence::Unavailable(UnavailableReason::NotObserved),
        geometry: Evidence::Unavailable(UnavailableReason::NotObserved),
        observation: None, pen_transition: None,
    }
}

/// One unmatched single-record row of `sample` at `at_us`, through `held`.
pub(super) fn observe(held: &mut PhysicalHeld, sample: InputSample, at_us: i64, tick: Option<u32>) -> HeldInput {
    observe_packet(held, collected(sample, at_us, tick))
}

/// One unmatched single-record row of `packet`, through `held`.
pub(crate) fn observe_packet(held: &mut PhysicalHeld, packet: CollectedInput) -> HeldInput {
    let correlated = CorrelatedInput {
        first: pending(packet), partners: Vec::new(), correlation: Correlation::Unmatched,
        promotion: None, cluster: None, absorbed: Vec::new(),
    };
    held.observe(NormalizedInput::new(correlated, false, |_, _| None))
}

/// Diagnostic only. Tick equality cannot establish event identity.
#[cfg(feature="dev-log")]
pub(crate) fn pair_tick_delta(row: &CorrelatedInput) -> Option<u32> {
    let a = row.first.packet.receipt.message_tick_ms?.0;
    let b = row.partners.first()?.packet.receipt.message_tick_ms?.0;
    Some(a.wrapping_sub(b).min(b.wrapping_sub(a)))
}
