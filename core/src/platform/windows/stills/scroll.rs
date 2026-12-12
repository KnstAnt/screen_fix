//! Scroll bursts (ALG §8.3): approved scroll ticks of one device and axis
//! join one burst, which ends `SCROLL_US` after its last tick with a next and
//! a settled still.

use crate::{
    capture::input::WheelAxis,
    protocol::{DeviceId, EventRef, Evidence, SessionTimeUs},
};

use super::super::{native::FrameHistory, still_time::Interval};
use super::{
    NEXT_US, Stills,
    private::Opening,
    slot::{DropReason, Public, Role, Selected, SlotOutcome, State, Trigger},
};

/// The quiet time after a scroll tick that ends its burst.
pub(super) const SCROLL_US: i64 = 300_000;
pub(super) const MAX_SCROLLS: usize = 32;

pub(super) struct Scroll {
    device: Option<DeviceId>,
    axis: WheelAxis,
    interval: Interval,
    pub(super) end: SessionTimeUs,
    operation: crate::protocol::ObservationId,
    links: [Option<std::sync::mpsc::Receiver<EventRef>>; 2],
    pub(super) next: Selected,
}

impl Scroll {
    pub(super) fn protects(&self, frame: &super::super::native::HeldFrame) -> bool {
        self.next.retained().is_some_and(|next| next.metadata.id == frame.metadata.id)
            && self.interval.contains(&frame.metadata)
    }

    #[cfg(test)]
    pub(super) fn fixture(frame: std::rc::Rc<super::super::native::HeldFrame>) -> Self {
        let meta = &frame.metadata;
        Self { device: None, axis: WheelAxis::Vertical,
            interval: Interval { geometry: meta.geometry.id, capture: meta.id.epoch, admission: meta.admission,
                elevated_visit: meta.elevated_visit() },
            end: SessionTimeUs(meta.source_t_us.0 - 1),
            links: [None, None],
            operation: crate::protocol::ObservationId(1),
            next: Selected::Retained(frame) }
    }

    /// The next and settled slots of this burst, in `states` order.
    fn observations(self, states: [State; 2]) -> [Public; 2] {
        let device = Evidence::from_option(self.device, crate::protocol::UnavailableReason::Ambiguous);
        let [next, settled] = states;
        let mut links = self.links.into_iter();
        [(Trigger::Next, next), (Trigger::Settled, settled)].map(|(trigger, state)| Public {
            operation: Some(self.operation), link: links.next().flatten(), interval: Some(self.interval), scroll_device: Some(device),
            ..Public::new(trigger, Role::Image, self.end, self.interval.geometry, self.interval.admission, state)
        })
    }

    fn dropped_observations(self, reason: DropReason) -> [Public; 2] {
        self.observations([State::dropped(reason), State::dropped(reason)])
    }
}

impl Stills {
    pub(super) fn scroll_step(&mut self, history: &FrameHistory, now: SessionTimeUs, input_before: Option<SessionTimeUs>) {
        let mut index = 0;
        while index < self.scrolls.len() {
            self.holds.resolve_buffer(&mut self.scrolls[index].next, history);
            let burst = &self.scrolls[index];
            let pending_prefix = input_before.is_none_or(|before| before <= burst.end);
            let can_wait = now.0.saturating_sub(burst.end.0) < NEXT_US;
            if burst.end > now || can_wait && pending_prefix {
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
        self.quiet.invalidate(scroll.end);
        for slot in scroll.observations([State::Selected(next), State::Settling]) {
            self.push_public(slot);
        }
    }

    /// Join an approved scroll tick to its burst (ALG §8.3). False when the
    /// tick only extends a running burst, whose slots stand for it.
    pub(super) fn stage_scroll(&mut self, opening: &mut Opening, axis: WheelAxis,
        interval: Interval, history: &FrameHistory,
    ) -> bool {
        let at = opening.request.time.recv_t_us;
        // Ticks without a device form one unknown-device burst per monitor and axis;
        // known devices are never merged with each other (ALG §8.3).
        let existing = self.scrolls.iter().position(|scroll| {
            scroll.interval == interval && scroll.device == opening.request.device && scroll.axis == axis
        });
        let end = SessionTimeUs(at.0.saturating_add(SCROLL_US));
        let burst = Scroll { device: opening.request.device, axis, interval, end, operation: opening.request.id,
            links: std::mem::take(&mut opening.scroll_links), next: Selected::Waiting };
        if let Some(index) = existing {
            let old = std::mem::replace(&mut self.scrolls[index], burst);
            if at < old.end {
                self.quiet.invalidate(at);
                return false;
            }
            self.finish_scroll(old, history);
        } else if self.scrolls.len() < MAX_SCROLLS {
            self.scrolls.push(burst);
        } else {
            // Terminal rows need journal reservations, but no still job slots.
            let reason = DropReason::ScrollBurstCapacity;
            for mut slot in burst.dropped_observations(reason) {
                if let Some(reservation) = self.rows.reserve_public(self.receipt, slot.fallback(reason), slot.link.take()) {
                    reservation.finish(slot.row(&SlotOutcome::dropped(reason), &mut self.drop_log));
                }
            }
        }
        true
    }
}
