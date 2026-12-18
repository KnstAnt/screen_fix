//! Scroll bursts (ALG §8.3): approved scroll ticks of one device and axis
//! join one burst, which ends `SCROLL_US` after its last tick with a next and
//! a settled still.

use crate::{
    capture::input::WheelAxis,
    protocol::{DeviceId, Evidence, SessionTimeUs},
};

use super::super::{native::FrameHistory, still_time::Interval};
use super::{
    Stills,
    private::Opening,
    slot::{DropReason, Public, Role, Selected, SlotOutcome, State, Trigger},
};

/// The quiet time after a scroll tick that ends its burst.
pub(in crate::platform::windows) const SCROLL_US: i64 = 300_000;
/// Time allowed to certify the input prefix after the burst ends.
pub(super) const PREFIX_US: i64 = 1_000_000;
pub(super) const MAX_SCROLLS: usize = 32;

pub(super) struct Scroll {
    device: Option<DeviceId>,
    axis: WheelAxis,
    interval: Interval,
    pub(super) end: SessionTimeUs,
    links: [Option<crate::package::journal::EventKey>; 2],
    pub(super) next: Selected,
}

impl Scroll {
    #[cfg(test)]
    pub(super) fn fixture(meta: &crate::capture::frame::FrameMetadata) -> Self {
        Self { device: None, axis: WheelAxis::Vertical,
            interval: Interval { geometry: meta.geometry.id, capture: meta.id.epoch, admission: meta.admission,
                elevated: meta.capture_source == crate::package::metadata::SelectedSourceKind::Elevated },
            end: SessionTimeUs(meta.source_t_us.0 - 1),
            links: [None, None],
            next: Selected::Retained(meta.id) }
    }

    /// The next and settled slots of this burst, in `states` order.
    fn observations(self, states: [State; 2]) -> [Public; 2] {
        let device = Evidence::from_option(self.device, crate::protocol::UnavailableReason::Ambiguous);
        let [next, settled] = states;
        let mut links = self.links.into_iter();
        [(Trigger::Next, next), (Trigger::Settled, settled)].map(|(trigger, state)| Public {
            link: links.next().flatten(), interval: Some(self.interval), scroll_device: Some(device),
            ..Public::new(trigger, Role::Image, self.end, self.interval.geometry, self.interval.admission, state)
        })
    }

    fn dropped_observations(self, reason: DropReason) -> [Public; 2] {
        self.observations([State::dropped(reason), State::dropped(reason)])
    }
}

impl Stills {
    pub(super) fn scroll_step(&mut self, history: &FrameHistory, now: SessionTimeUs, input_before: Option<SessionTimeUs>) -> SessionTimeUs {
        let mut before = self.receipt;
        let mut index = 0;
        while index < self.scrolls.len() {
            let burst = &self.scrolls[index];
            let pending_prefix = input_before.is_none_or(|before| before <= burst.end);
            let can_wait = now.0.saturating_sub(burst.end.0) < PREFIX_US;
            if burst.end > now || can_wait && pending_prefix {
                // Both delayed links belong to the same original scroll tick.
                if let Some(key) = &burst.links[0] { before = before.min(**key); }
                if burst.end <= now && burst.next.needs_next(history) {
                    let (interval, end) = (burst.interval, burst.end);
                    let next = self.select_next(history, interval, end);
                    self.scrolls[index].next = next;
                }
                index += 1;
                continue;
            }
            let scroll = self.scrolls.remove(index);
            if pending_prefix {
                self.drop_scroll(scroll, DropReason::ScrollEndUncertified);
            } else {
                self.finish_scroll(scroll, history);
            }
        }
        before
    }

    /// All input preceding the exclusive boundary has now been consumed.
    pub(super) fn finish_scroll_prefix(&mut self, history: &FrameHistory, cutoff: SessionTimeUs, stopping: bool) {
        for scroll in std::mem::take(&mut self.scrolls) {
            if scroll.end < cutoff {
                self.finish_scroll(scroll, history);
            } else {
                self.drop_scroll(scroll, DropReason::at_boundary(stopping,
                    DropReason::StopBeforeScrollEnd, DropReason::PauseBeforeScrollEnd));
            }
        }
    }

    pub(super) fn drop_scroll(&mut self, scroll: Scroll, reason: DropReason) {
        for slot in scroll.dropped_observations(reason) {
            self.push_public(slot);
        }
    }

    fn finish_scroll(&mut self, mut scroll: Scroll, history: &FrameHistory) {
        let next = match std::mem::replace(&mut scroll.next, Selected::Waiting) {
            choice if choice.needs_next(history) => self.select_next(history, scroll.interval, scroll.end),
            selected => selected,
        };
        let settled = self.settling_from_next(scroll.end, &next);
        for slot in scroll.observations([State::Selected(next), settled]) {
            self.push_public(slot);
        }
    }

    /// Join an approved scroll tick to its burst (ALG §8.3). False when the
    /// tick only extends a running burst, whose slots stand for it.
    pub(super) fn stage_scroll(&mut self, opening: &mut Opening, axis: WheelAxis,
        interval: Interval, at: SessionTimeUs, history: &FrameHistory,
    ) -> bool {
        // Ticks without a device form one unknown-device burst per monitor and axis;
        // known devices are never merged with each other (ALG §8.3).
        let existing = self.scrolls.iter().position(|scroll| {
            scroll.interval == interval && scroll.device == opening.request.device && scroll.axis == axis
        });
        let end = SessionTimeUs(at.0.saturating_add(SCROLL_US));
        let burst = Scroll { device: opening.request.device, axis, interval, end,
            links: std::mem::take(&mut opening.scroll_links), next: Selected::Waiting };
        if let Some(index) = existing {
            let old = std::mem::replace(&mut self.scrolls[index], burst);
            if at < old.end {
                return false;
            }
            self.finish_scroll(old, history);
        } else if self.scrolls.len() < MAX_SCROLLS {
            self.scrolls.push(burst);
        } else {
            // Terminal rows need journal reservations, but no still job slots.
            let reason = DropReason::ScrollBurstCapacity;
            let mut ready = Vec::with_capacity(2);
            for mut slot in burst.dropped_observations(reason) {
                if let Some(reservation) = self.rows.reserve_public(self.receipt, slot.link.take()) {
                    ready.push(reservation.complete(slot.row(&SlotOutcome::dropped(reason), &mut self.drop_log)));
                }
            }
            self.rows.finish_batch(ready);
        }
        true
    }
}
