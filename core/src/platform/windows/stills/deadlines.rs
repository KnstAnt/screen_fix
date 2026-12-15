//! Existing selection deadlines exposed to the CPU buffer owner.
use std::time::{Duration, Instant};
use crate::protocol::SessionTimeUs;
use super::{Stills, Command, NEXT_US, SETTLED_US, slot::{State, Selected}};

impl Stills {
    pub fn next_deadline(&self, session: SessionTimeUs, now: Instant) -> Option<Instant> {
        let mut next = None;
        let mut offer = |at: SessionTimeUs| {
            let at = now + Duration::from_micros(at.0.saturating_sub(session.0).max(0) as u64);
            next = Some(next.map_or(at, |old: Instant| old.min(at)));
        };
        if self.again { offer(session); }
        if let Some(start) = &self.start { offer(SessionTimeUs(start.at.0.saturating_add(SETTLED_US))); }
        for slot in &self.public {
            match slot.state {
                State::Settling => offer(SessionTimeUs(slot.at.0.saturating_add(SETTLED_US))),
                State::Selected(Selected::Waiting | Selected::AwaitNext(_)) => offer(SessionTimeUs(slot.at.0.saturating_add(NEXT_US))),
                _ => {}
            }
        }
        for burst in &self.scrolls {
            offer(if burst.end > session { burst.end } else { SessionTimeUs(burst.end.0.saturating_add(super::scroll::PREFIX_US)) });
        }
        // Once eligible, certification/publication events drive further service.
        if let Some(candidate) = self.quiet.candidate() {
            let at = SessionTimeUs(candidate.since.0.saturating_add(super::settle::QUIET_US));
            if at > session { offer(at); }
        }
        offer(self.observer.at);
        for command in &self.deferred {
            let at = match command { Command::Opening(entry) => entry.request.time.recv_t_us, Command::Rest(rest) => rest.at };
            if at > session { offer(at); }
        }
        if let Some(save) = self.deferred_save.as_ref() {
            let at = save.confirmation.time().recv_t_us;
            offer(at);
        }
        drop(offer);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{slot::{Public, Trigger, Role}, scheduling_tests::opening};
    use crate::{capture::observation::ProvisionalInputKind, protocol::{AdmissionEpoch, GeometryId, GeometryEpoch, MonitorId}};
    fn fixture() -> Stills {
        let (_, mut rows, _worker) = super::super::still_png::Worker::new(1);
        let (_, stills) = Stills::new(rows.remove(0), Default::default());
        stills
    }
    #[test]
    fn e4_selection_and_observe_deadlines_preserve_original_times() {
        let mut stills = fixture();
        let now = Instant::now();
        let geometry = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) };
        stills.public.push_back(Public::new(Trigger::Next, Role::Image, SessionTimeUs(100_000), geometry,
            AdmissionEpoch(1), State::Selected(Selected::Waiting)));
        // Observe wakes first. Move it past the selection to isolate Next.
        assert_eq!(stills.next_deadline(SessionTimeUs(200_000), now), Some(now + Duration::from_micros(1_800_000)));
        stills.observer.at = SessionTimeUs(12_000_000);
        assert_eq!(stills.next_deadline(SessionTimeUs(200_000), now), Some(now + Duration::from_micros(9_900_000)));
        // Repeated service schedules the SAME absolute domain bound.
        assert_eq!(stills.next_deadline(SessionTimeUs(700_000), now + Duration::from_micros(500_000)),
            Some(now + Duration::from_micros(9_900_000)));
        stills.public.clear();
        stills.observer.at = SessionTimeUs(2_000_000);
        assert_eq!(stills.next_deadline(SessionTimeUs(200_000), now), Some(now + Duration::from_micros(1_800_000)));
        assert!(!stills.has_selected_work());
    }
    #[test]
    fn r17_next_deadline_is_independent_of_scroll_certification() {
        let mut stills = fixture();
        let now = Instant::now();
        let frame = super::super::super::readback::fixture_pixels(1);
        let burst = super::super::scroll::Scroll::fixture(&frame.metadata);
        let at = burst.end;
        stills.observer.at = SessionTimeUs(at.0 + 12_000_000);
        stills.public.push_back(Public::new(Trigger::Next, Role::Image, at, frame.metadata.geometry.id,
            frame.metadata.admission, State::Selected(Selected::AwaitNext(None))));
        stills.scrolls.push(burst);
        assert_eq!(stills.next_deadline(at, now), Some(now + Duration::from_secs(1)));
        stills.scrolls.clear();
        assert_eq!(stills.next_deadline(at, now), Some(now + Duration::from_secs(10)));
    }

    #[test]
    fn e4_deferred_and_batch_work_cannot_lose_its_next_service() {
        let mut stills = fixture();
        let now = Instant::now();
        stills.deferred.push_back(opening(ProvisionalInputKind::PreAction, 1, 100_000));
        assert_eq!(stills.next_deadline(SessionTimeUs(50_000), now), Some(now + Duration::from_micros(50_000)));
        assert_eq!(stills.next_deadline(SessionTimeUs(100_000), now),
            Some(now + Duration::from_micros(1_900_000)));
        stills.again = true;
        assert_eq!(stills.next_deadline(SessionTimeUs(100_000), now), Some(now));
    }
}
