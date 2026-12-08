//! Existing selection deadlines exposed to the event-driven capture owner.
use std::time::{Duration, Instant};
use crate::protocol::SessionTimeUs;
use super::{Stills, Command, NEXT_US, SETTLED_US, PRIVATE_SLOTS, slot::{State, Selected}};
use super::super::{context::ELEVATED_FRAME_WAIT_US, still_png};

impl Stills {
    pub fn retirement_deadline(&self, session: SessionTimeUs, now: Instant, png: &still_png::Inbox) -> Option<Instant> {
        self.pending.iter().map(|entry| now + Duration::from_micros(
            entry.decision_deadline().0.saturating_sub(session.0).max(0) as u64))
            .chain(self.has_selected_work().then(|| png.progress_deadline())).min()
    }

    pub fn next_deadline(&self, session: SessionTimeUs, now: Instant, png: &still_png::Inbox) -> Option<Instant> {
        let mut next = None;
        let mut offer = |at: SessionTimeUs| {
            let at = now + Duration::from_micros(at.0.saturating_sub(session.0).max(0) as u64);
            next = Some(next.map_or(at, |old: Instant| old.min(at)));
        };
        if self.again { offer(session); }
        if let Some(start) = &self.start { offer(SessionTimeUs(start.at.0.saturating_add(SETTLED_US))); }
        for entry in &self.pending { offer(entry.decision_deadline()); }
        for slot in &self.public {
            match slot.state {
                State::Settling => offer(SessionTimeUs(slot.at.0.saturating_add(SETTLED_US))),
                State::Selected(Selected::Waiting) => offer(SessionTimeUs(slot.at.0.saturating_add(NEXT_US))),
                _ => {}
            }
        }
        for burst in &self.scrolls {
            offer(if burst.end > session { burst.end } else { SessionTimeUs(burst.end.0.saturating_add(NEXT_US)) });
        }
        // Once eligible, certification/publication events drive further service.
        if let Some(candidate) = self.quiet.candidate() {
            let at = SessionTimeUs(candidate.since.0.saturating_add(super::settle::QUIET_US));
            if at > session { offer(at); }
        }
        offer(self.observer.at);
        if self.pending.len() < PRIVATE_SLOTS {
            for command in &self.deferred {
                let at = match command { Command::Opening(entry) => entry.request.time.recv_t_us, Command::Rest(rest) => rest.at };
                let bound = if at > session { at } else { SessionTimeUs(at.0.saturating_add(ELEVATED_FRAME_WAIT_US)) };
                // Already due commands can be fenced by an earlier deferred command.
                // Their blocker supplies its own deadline or permission wake.
                if bound > session { offer(bound); }
            }
        }
        if let Some(save) = self.deferred_saves.front() {
            let at = save.confirmation.time().recv_t_us;
            offer(if at > session { at } else { SessionTimeUs(at.0.saturating_add(ELEVATED_FRAME_WAIT_US)) });
        }
        drop(offer);
        if self.has_selected_work() { next = Some(next.map_or(png.progress_deadline(), |at| at.min(png.progress_deadline()))); }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{slot::{Public, Trigger, Role}, scheduling_tests::opening};
    use crate::{capture::observation::ProvisionalInputKind, protocol::{AdmissionEpoch, GeometryId, GeometryEpoch, MonitorId}};
    fn fixture() -> (Stills, still_png::Inbox) {
        let (png, mut rows, _worker) = still_png::Worker::new(1);
        let (_, stills) = Stills::new(rows.remove(0), std::sync::Arc::default());
        (stills, png)
    }
    #[test]
    fn e4_selection_and_observe_deadlines_preserve_original_times() {
        let (mut stills, png) = fixture();
        let now = Instant::now();
        let geometry = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) };
        stills.public.push_back(Public::new(Trigger::Next, Role::Image, SessionTimeUs(100_000), geometry,
            AdmissionEpoch(1), State::Selected(Selected::Waiting)));
        assert_eq!(stills.next_deadline(SessionTimeUs(200_000), now, &png), Some(now + Duration::from_micros(900_000)));
        // Repeated service schedules the SAME absolute domain bound.
        assert_eq!(stills.next_deadline(SessionTimeUs(700_000), now + Duration::from_micros(500_000), &png),
            Some(now + Duration::from_micros(900_000)));
        stills.public.clear();
        assert_eq!(stills.next_deadline(SessionTimeUs(200_000), now, &png), Some(now + Duration::from_micros(1_800_000)));
        // Missing/format mode must not wait on an unserviced Observe timer.
        assert_eq!(stills.retirement_deadline(SessionTimeUs(3_000_000), now, &png), None);
    }
    #[test]
    fn e4_deferred_and_batch_work_cannot_lose_its_next_service() {
        let (mut stills, png) = fixture();
        let now = Instant::now();
        stills.deferred.push_back(opening(ProvisionalInputKind::PreAction, 1, 100_000));
        assert_eq!(stills.next_deadline(SessionTimeUs(50_000), now, &png), Some(now + Duration::from_micros(50_000)));
        assert_eq!(stills.next_deadline(SessionTimeUs(100_000), now, &png),
            Some(now + Duration::from_micros(ELEVATED_FRAME_WAIT_US as u64)));
        stills.again = true;
        assert_eq!(stills.next_deadline(SessionTimeUs(100_000), now, &png), Some(now));
    }
}
