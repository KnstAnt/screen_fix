//! Journal reservations and frame selection for recognized input actions.

use crate::{
    capture::observation::{ProvisionalInputKind, ProvisionalInputObservation},
    config::{DeviceCalibration, ResolvedCaptureConfig},
    package::outcome::LossReason,
    protocol::{
        DeviceId, Evidence, MonitorId, SessionTimeUs,
        ipc::elevated::VisitBinding,
    },
};

use super::super::{
    native::FrameHistory,
    still_rows,
    still_time::{self, Adjustment, Interval},
};
use super::{
    Step, Stills,
    slot::{DropReason, Public, Role, Selected, State, Trigger},
};

/// The still rows reserved for one action: a pre-motion or pre-action trigger
/// reserves one row whose before and seen halves are `rows` (IMG-2); a next
/// trigger reserves its next and settled rows.
pub(in crate::platform::windows) struct EarlyRows {
    lane: still_rows::Rows,
    paired: bool,
    rows: [EarlyRow; 2],
}

/// The journal rows an action of this kind reserves.
pub(in crate::platform::windows) fn trigger_rows(kind: ProvisionalInputKind) -> usize {
    if Trigger::from(kind).paired() { 1 } else { 2 }
}

/// A private still-row reservation stays uncounted until its action is approved.
enum EarlyRow {
    Reserved(still_rows::Reservation),
    Unavailable(LossReason),
    HandedOff,
}

impl EarlyRow {
    fn reserve(lane: &still_rows::Rows, at: SessionTimeUs) -> Self {
        match lane.reserve(at) {
            Ok(reservation) => Self::Reserved(reservation),
            Err(reason) => Self::Unavailable(reason),
        }
    }
}

impl EarlyRows {
    pub fn reserve(lane: &still_rows::Rows, at: SessionTimeUs, kind: ProvisionalInputKind) -> Self {
        let paired = Trigger::from(kind).paired();
        let rows = if paired {
            match lane.reserve_pair(at) {
                Ok([before, seen]) => [EarlyRow::Reserved(before), EarlyRow::Reserved(seen)],
                Err(reason) => [EarlyRow::Unavailable(reason), EarlyRow::Unavailable(reason)],
            }
        } else {
            [EarlyRow::reserve(lane, at), EarlyRow::reserve(lane, at)]
        };
        Self { lane: lane.clone(), paired, rows }
    }

    pub fn append_input_links(&self, at: SessionTimeUs, links: &mut crate::package::journal::EventLinks) {
        // Before and Seen share one operation per display, not per input.
        let start = links.len();
        for (index, row) in self.rows.iter().enumerate() {
            match row {
                EarlyRow::Reserved(row) => {
                    if !self.paired || links.len() == start { links.push(row.operation()); }
                }
                EarlyRow::Unavailable(reason) => { if !self.paired || index == 0 { self.lane.note_loss(at, *reason); } }
                EarlyRow::HandedOff => {}
            }
        }
    }

    /// No frame slot exists. A paired registration carries one complete
    /// Before/Seen result. Next and Settled retain separate operations.
    pub fn unrouted(mut self, request: ProvisionalInputObservation, monitor: Option<MonitorId>) {
        let role = if self.paired { Role::Before } else { Role::Image };
        let count = trigger_rows(request.kind);
        let mut ready = Vec::with_capacity(count);
        for (index, trigger) in [Trigger::from(request.kind), Trigger::Settled].into_iter().take(count).enumerate() {
            if let Some(row) = self.take(index) {
                ready.push(row.complete(super::StillRow::unrouted(trigger, role, request.time.recv_t_us, request.geometry,
                    request.admission, monitor)));
            }
        }
        self.lane.finish_batch(ready);
    }

    fn take(&mut self, index: usize) -> Option<still_rows::Reservation> {
        match std::mem::replace(&mut self.rows[index], EarlyRow::HandedOff) {
            EarlyRow::Reserved(reservation) => Some(reservation),
            other => {
                self.rows[index] = other;
                None
            }
        }
    }
}

pub(super) struct Opening {
    pub(super) raw_click: bool,
    pub(super) request: ProvisionalInputObservation,
    pub(super) visit: Option<VisitBinding>,
    pub(super) rows: EarlyRows,
    pub(super) scroll_links: [Option<crate::package::journal::EventKey>; 2],
    #[cfg(any(test, feature = "dev-log"))]
    pub(super) dispatched: std::time::Instant,
    #[cfg(feature = "dev-log")]
    pub(super) dispatched_session_us: Option<i128>,
}

pub(super) enum ActionSelection {
    Preceding { adjustment: Adjustment, before: Selected, seen: Selected },
    Next(Selected),
    /// No still can be selected for the approved action, with the reason.
    Unavailable(DropReason),
}

impl Stills {
    pub(super) fn select_action(&mut self, mut opening: Opening, step: Step<'_>) {
        let request = opening.request;
        let at = request.time.recv_t_us;
        // The occurrence governs the action. Keep the receipt on journal slots and deadlines.
        let end = request.time.source_t_us.unwrap_or(at);
        let mode = step.mode;
        let raw_click = opening.raw_click && request.kind == ProvisionalInputKind::PreAction
            && request.geometry == Evidence::Observed(mode.geometry.id) && request.admission == step.admission;
        let choice = step.policy.action_selection(mode.geometry.id, mode.capture_epoch, step.admission, end,
            request.foreground_at_receipt, opening.visit, raw_click);
        let interval = choice.map(|(interval, _)| interval);
        let window = choice.and_then(|(_, window)| window);
        #[cfg(feature = "dev-log")]
        if interval.is_none() || request.geometry != Evidence::Observed(mode.geometry.id) || request.admission != step.admission {
            let point = crate::package::revocation::timeline::Bounds { earliest: end, latest: end };
            let bans = &step.policy.bans;
            let (foreground, admission) = bans.open_sources(step.admission, point);
            crate::devlog::devlog!("still_selection", "selector=opening result=no_matching_interval source_matches={} geometry_matches={} admission_matches={} recv_us={} at_us={} proof={} elevated={} open_foreground={} open_admission={} closed_ban={} raw_click={}",
                interval.is_some(), request.geometry == Evidence::Observed(mode.geometry.id), request.admission == step.admission,
                at.0, end.0, request.foreground_at_receipt.is_some(), opening.visit.is_some(), foreground, admission,
                bans.closed_prohibition(step.admission, point), raw_click);
        }
        let interval = interval.filter(|_| request.geometry == Evidence::Observed(mode.geometry.id)
            && request.admission == step.admission);
        // An unread refresh rate selects no seen boundary (`UnknownRefresh`).
        let refresh = mode.refresh_numerator.zip(mode.refresh_denominator).map_or((0, 0), |(numerator, denominator)| (numerator, denominator.get()));
        let Evidence::Observed(geometry) = request.geometry else { return };
        let trigger = Trigger::from(request.kind);
        if let ProvisionalInputKind::Scroll { axis } = request.kind && let Some(interval) = interval
            && !self.stage_scroll(&mut opening, axis, interval, end, step.history) {
            return;
        }
        let selection = if let Some(interval) = interval {
            match request.kind {
                ProvisionalInputKind::PreMotion | ProvisionalInputKind::PreAction | ProvisionalInputKind::Scroll { .. } => {
                    match Adjustment::for_event(request.time, || calibration(step.config, request.device, interval)) {
                        Ok(adjustment) => {
                            let (before, seen) = self.choose_pair(step.history, interval, adjustment, refresh, window, at);
                            ActionSelection::Preceding { adjustment, before, seen }
                        }
                        Err(_) => ActionSelection::Unavailable(DropReason::AdjustmentFailed),
                    }
                }
                ProvisionalInputKind::Next => ActionSelection::Next(self.select_next(step.history, interval, end)),
            }
        } else {
            ActionSelection::Unavailable(DropReason::NoApprovedInterval)
        };
        let slots = match selection {
            ActionSelection::Preceding { adjustment, before, seen } => [
                (1, trigger, Role::Seen, Some(adjustment), State::Selected(seen)),
                (0, trigger, Role::Before, Some(adjustment), State::Selected(before)),
            ],
            ActionSelection::Next(selected) => {
                let settled = self.settling_from_next(end, &selected);
                [
                    (0, trigger, Role::Image, request.time.source_t_us.map(Adjustment::provider), State::Selected(selected)),
                    (1, Trigger::Settled, Role::Image, None, settled),
                ]
            }
            ActionSelection::Unavailable(reason) if matches!(trigger, Trigger::Next) => [
                (0, trigger, Role::Image, None, State::dropped(reason)),
                (1, Trigger::Settled, Role::Image, None, State::dropped(reason)),
            ],
            ActionSelection::Unavailable(reason) => [
                (0, trigger, Role::Before, None, State::dropped(reason)),
                (1, trigger, Role::Seen, None, State::dropped(reason)),
            ],
        };
        for (index, trigger, role, adjustment, state) in slots {
            self.enqueue_public(Public {
                interval, adjustment, reservation: opening.rows.take(index),
                ..Public::new(trigger, role, at, geometry, request.admission, state)
            });
        }
    }

    fn choose_pair(&mut self, history: &FrameHistory, interval: Interval, adjustment: Adjustment,
        refresh: (u32, u32), window: Option<crate::package::revocation::timeline::Bounds>,
        _receipt: SessionTimeUs) -> (Selected, Selected) {
        let pair = still_time::preceding_in_window(history, interval, adjustment, refresh, window);
        #[cfg(feature = "dev-log")]
        if let Some(window) = window {
            let describe = |frame: Result<&super::super::native::NativeFrame, still_time::Missing>|
                frame.map(|f| (_receipt.0.saturating_sub(f.metadata.source_t_us.0), self.copies.contains_key(&f.metadata.id)));
            crate::devlog::devlog!("still_selection",
                "selector=preaction_fallback recv_us={} adjusted_us={} last_us={} before_age_us_present={:?} seen_age_us_present={:?}",
                _receipt.0, adjustment.boundary.0, window.latest.0, describe(pair.before), describe(pair.seen));
        }
        let before = self.retain(pair.before);
        let seen = self.retain(pair.seen);
        (before, seen)
    }

}

/// The receipt-delay calibration of an ordinary input device. Input of an
/// elevated visit has none.
fn calibration(config: &ResolvedCaptureConfig, device: Option<DeviceId>, interval: Interval) -> Option<DeviceCalibration> {
    device.filter(|_| !interval.elevated).and_then(|device| config.calibration(device).observed())
}

#[test]
fn resolved_calibration_cannot_cross_helper_namespaces() {
    let owner = super::super::WorkerSession::still_fixture(std::env::temp_dir());
    let base = owner.config();
    let measured = DeviceCalibration { device: DeviceId(1),
        receipt_delay_p999_us: crate::protocol::UncertaintyUs(2_500),
        calibration_revision: std::num::NonZeroU16::MIN };
    let config = ResolvedCaptureConfig::new(base.output_root().to_owned(), base.monitors().to_vec(),
        base.profile().clone(), vec![measured]).unwrap();
    let sample = super::super::readback::fixture_pixels(1);
    let ordinary = Interval { geometry: sample.metadata.geometry.id, capture: sample.metadata.id.epoch,
        admission: sample.metadata.admission, elevated: false };
    assert_eq!(calibration(&config, Some(DeviceId(1)), ordinary), Some(measured));
    assert_eq!(calibration(&config, Some(DeviceId(2)), ordinary), None);
    assert_eq!(calibration(&config, Some(DeviceId(1)), Interval { elevated: true, ..ordinary }), None);
}
