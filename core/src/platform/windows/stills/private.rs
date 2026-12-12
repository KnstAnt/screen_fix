//! Journal reservations and frame selection for recognized input actions.

use std::sync::mpsc;

use crate::{
    capture::observation::{ProvisionalInputKind, ProvisionalInputObservation},
    config::{DeviceCalibration, ResolvedCaptureConfig},
    package::outcome::LossReason,
    protocol::{
        AdmissionEpoch, DeviceId, EventRef, Evidence, GeometryId, SessionTimeUs,
        ipc::elevated::VisitBinding,
    },
};

use super::super::{
    native::FrameHistory,
    still_png, still_rows,
    still_time::{self, Adjustment, Interval},
};
use super::{
    Step, Stills,
    slot::{DropReason, Public, Role, Selected, State, Trigger, fallback_row},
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
        match lane.reserve(at, None) {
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

    pub fn attach_fallbacks(&mut self, kind: ProvisionalInputKind, geometry: Evidence<GeometryId>,
        admission: AdmissionEpoch, at: SessionTimeUs, missing: DropReason,
    ) -> Vec<mpsc::SyncSender<EventRef>> {
        let mut links = Vec::new();
        let trigger = Trigger::from(kind);
        let roles = if trigger.paired() {
            [(trigger, Role::Before); 2]
        } else {
            [(Trigger::Next, Role::Image), (Trigger::Settled, Role::Image)]
        };
        // Both halves of a paired row share its reservation and fallback.
        for (index, (trigger, role)) in roles.into_iter().enumerate().take(if self.paired { 1 } else { 2 }) {
            let fallback = fallback_row(trigger, role, at, geometry, admission, None, missing);
            let lost = match &mut self.rows[index] {
                EarlyRow::Reserved(row) => {
                    let (send, receive) = mpsc::sync_channel(1);
                    match row.attach_fallback(&self.lane, fallback, Some(receive)) {
                        Ok(()) => { links.push(send); None }
                        Err(reason) => Some(reason),
                    }
                }
                EarlyRow::Unavailable(reason) => Some(*reason),
                EarlyRow::HandedOff => None,
            };
            if let Some(reason) = lost {
                self.rows[index] = EarlyRow::Unavailable(reason);
                if self.paired {
                    self.rows[1] = EarlyRow::Unavailable(reason);
                }
                self.lane.note_loss(at, reason);
            }
        }
        links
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

    fn suppress(self) {
        for row in self.rows {
            if let EarlyRow::Reserved(reservation) = row {
                reservation.suppress();
            }
        }
    }
}

pub(super) struct Opening {
    pub(super) request: ProvisionalInputObservation,
    pub(super) visit: Option<VisitBinding>,
    pub(super) rows: EarlyRows,
    pub(super) scroll_links: [Option<mpsc::Receiver<EventRef>>; 2],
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
    pub(super) fn select_action(&mut self, mut opening: Opening, step: Step<'_>, interval: Option<Interval>) {
        let request = opening.request;
        let at = request.time.recv_t_us;
        let mode = step.mode;
        #[cfg(feature = "dev-log")]
        if interval.is_none() || request.geometry != Evidence::Observed(mode.geometry.id) || request.admission != step.admission {
            crate::devlog::devlog!("still_selection", "selector=opening result=no_matching_interval source_matches={} geometry_matches={} admission_matches={}",
                interval.is_some(), request.geometry == Evidence::Observed(mode.geometry.id), request.admission == step.admission);
        }
        let interval = interval.filter(|_| request.geometry == Evidence::Observed(mode.geometry.id)
            && request.admission == step.admission);
        // An unread refresh rate selects no seen boundary (`UnknownRefresh`).
        let refresh = mode.refresh_numerator.zip(mode.refresh_denominator).map_or((0, 0), |(numerator, denominator)| (numerator, denominator.get()));
        let Evidence::Observed(geometry) = request.geometry else { return };
        let trigger = Trigger::from(request.kind);
        if let ProvisionalInputKind::Scroll { axis } = request.kind && let Some(interval) = interval
            && !self.stage_scroll(&mut opening, axis, interval, step.history) {
            opening.rows.suppress();
            return;
        }
        if matches!(trigger, Trigger::PreAction | Trigger::Next) { self.quiet.invalidate(at); }
        let selection = if let Some(interval) = interval {
            match request.kind {
                ProvisionalInputKind::PreMotion | ProvisionalInputKind::PreAction | ProvisionalInputKind::Scroll { .. } => {
                    match Adjustment::from_receipt(at, calibration(step.config, request.device, interval)) {
                        Ok(adjustment) => {
                            let (before, seen) = self.choose_pair(step.history, interval, adjustment, refresh);
                            ActionSelection::Preceding { adjustment, before, seen }
                        }
                        Err(_) => ActionSelection::Unavailable(DropReason::AdjustmentFailed),
                    }
                }
                ProvisionalInputKind::Next => ActionSelection::Next(self.select_next(step.history, interval, at)),
            }
        } else {
            ActionSelection::Unavailable(DropReason::NoApprovedInterval)
        };
        let slots = match selection {
            ActionSelection::Preceding { adjustment, before, seen } => [
                (1, trigger, Role::Seen, Some(adjustment), State::Selected(seen)),
                (0, trigger, Role::Before, Some(adjustment), State::Selected(before)),
            ],
            ActionSelection::Next(selected) => [
                (0, trigger, Role::Image, None, State::Selected(selected)),
                (1, Trigger::Settled, Role::Image, None, State::Settling),
            ],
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
            let Some(reservation) = opening.rows.take(index) else { continue };
            self.push_public(Public {
                operation: Some(request.id), interval, adjustment, reservation: Some(reservation),
                ..Public::new(trigger, role, at, geometry, request.admission, state)
            });
        }
    }

    fn choose_pair(&mut self, history: &FrameHistory, interval: Interval, adjustment: Adjustment,
        refresh: (u32, u32)) -> (Selected, Selected) {
        if let Some((input, notify)) = &self.selection {
            let (before, seen) = super::super::readback_selection::pair(input, notify.clone(),
                history, interval, adjustment, refresh);
            return (Selected::Buffer(before, still_png::Priority::BeforeSeen),
                Selected::Buffer(seen, still_png::Priority::BeforeSeen));
        }
        // Standalone still-owner fixtures do not start a recording download thread.
        let pair = still_time::preceding(history, interval, adjustment, refresh);
        let before = self.retain(pair.before, still_png::Priority::BeforeSeen);
        let seen = self.retain(pair.seen, still_png::Priority::BeforeSeen);
        (before, seen)
    }

}

/// The receipt-delay calibration of an ordinary input device. Input of an
/// elevated visit has none.
fn calibration(config: &ResolvedCaptureConfig, device: Option<DeviceId>, interval: Interval) -> Option<DeviceCalibration> {
    device.filter(|_| interval.elevated_visit.is_none()).and_then(|device| config.calibration(device).observed())
}
