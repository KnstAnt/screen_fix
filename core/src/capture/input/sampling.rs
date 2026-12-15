use std::collections::{BTreeMap, VecDeque};

use crate::protocol::{
    DeviceId, SessionTimeUs,
    ipc::{HidReport, HidReportResult, HidUsage, HidValue, InputSample},
};

use super::{Action, HeldInput};

const MOTION_IDLE_US: i64 = 16_667;
const MAX_PENDING: usize = 1_024;
const MAX_PEN_LANES: usize = 256;

pub(crate) enum Sampled {
    Retained(HeldInput),
    Thinned(HeldInput),
    Dropped(HeldInput),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Lane {
    Pointer,
    Pen(DeviceId, u16),
}

#[derive(Clone, Copy)]
struct Movement {
    at: SessionTimeUs,
    switches: u16,
}

struct Slot {
    input: HeldInput,
    pending: Option<Lane>,
    thinned: bool,
}

#[derive(Default)]
pub(crate) struct MotionSampler {
    movement: BTreeMap<Lane, Movement>,
    prefix: VecDeque<Slot>,
}

impl MotionSampler {
    pub fn push(&mut self, input: HeldInput, mut resolve: impl FnMut(Sampled)) {
        let first = input.first();
        let t = first.time.recv_t_us;
        self.expire(t);
        self.emit_ready(&mut resolve);
        if self.prefix.len() == MAX_PENDING && let Some(old) = self.prefix.pop_front() {
            // Return ownership only so the caller can release private reservations.
            resolve(Sampled::Dropped(old.input));
        }
        let sample = match &first.packet.sample {
            InputSample::Hid(report) if report.is_pen() => {
                let capabilities = hover(report);
                if capabilities.is_none() {
                    self.close_pen(report.device);
                }
                capabilities
            }
            InputSample::Hid(report) => {
                if super::pen::continuity_uncertain(report) {
                    self.close_pen(report.device);
                }
                None
            }
            _ if matches!(first.action, Action::Motion(_)) => {
                // Hardware delta evidence alone does not open/close a burst
                // while the pointer hook is healthy.
                input.normalized.cursor_motion.then_some((Lane::Pointer, 0))
            }
            _ => {
                self.close_lanes();
                None
            }
        };
        let pending = if let Some((lane, switches)) = sample.filter(|_| !input.held_motion) {
            let within_limit = lane == Lane::Pointer || self.movement.contains_key(&lane)
                || self.movement.len() < MAX_PEN_LANES;
            if within_limit {
                let previous = self.movement.insert(lane, Movement { at: t, switches });
                let continuous = previous.is_some_and(|previous| previous.switches == switches);
                if let Some(old) = self.prefix.iter_mut().rev().find(|slot| slot.pending == Some(lane)) {
                    old.pending = None;
                    old.thinned = continuous && previous.is_some_and(|previous| {
                        sample_window(previous.at) == sample_window(t)
                    });
                }
                continuous.then_some(lane)
            } else {
                None
            }
        } else {
            if input.held_motion {
                self.close_lanes();
            }
            None
        };
        self.prefix.push_back(Slot { input, pending, thinned: false });
        self.emit_ready(&mut resolve);
    }

    pub fn advance(&mut self, bound: SessionTimeUs, mut resolve: impl FnMut(Sampled)) {
        self.expire(bound);
        self.emit_ready(&mut resolve);
    }

    pub fn flush(&mut self, mut resolve: impl FnMut(Sampled)) {
        self.close_lanes();
        self.emit_ready(&mut resolve);
    }

    fn expire(&mut self, bound: SessionTimeUs) {
        self.movement.retain(|_, last| bound.0.saturating_sub(last.at.0) < MOTION_IDLE_US);
        for slot in &mut self.prefix {
            if slot.pending.is_some_and(|lane| !self.movement.contains_key(&lane)) {
                slot.pending = None;
            }
        }
    }

    fn close_pen(&mut self, device: DeviceId) {
        let is_device = |lane| matches!(lane, Lane::Pen(id, _) if id == device);
        self.movement.retain(|lane, _| !is_device(*lane));
        for slot in &mut self.prefix {
            if slot.pending.is_some_and(is_device) {
                slot.pending = None;
            }
        }
    }

    fn close_lanes(&mut self) {
        self.movement.clear();
        for slot in &mut self.prefix {
            slot.pending = None;
        }
    }

    fn emit_ready(&mut self, resolve: &mut impl FnMut(Sampled)) {
        while self.prefix.front().is_some_and(|slot| slot.pending.is_none()) {
            let Some(slot) = self.prefix.pop_front() else { break };
            resolve(if slot.thinned { Sampled::Thinned(slot.input) } else { Sampled::Retained(slot.input) });
        }
    }

    pub fn unresolved_before(&self) -> Option<SessionTimeUs> {
        self.prefix.front().map(|slot| slot.input.receipt())
    }
}

fn hover(report: &HidReport) -> Option<(Lane, u16)> {
    let (link, false) = super::pen::tip(report)? else { return None };
    let HidReportResult::Report(decoded) = &report.result else { return None };
    let mut coordinates = 0;
    let mut switches = 0;
    for field in decoded.fields.as_slice() {
        if matches!(field.value, HidValue::Unavailable
            | HidValue::Number { raw: None, .. } | HidValue::Angle { raw: None, .. })
        {
            return None;
        }
        match (field.usage, field.value) {
            (HidUsage::X, HidValue::Number { raw: Some(_), .. }) if field.link == link => coordinates |= 1,
            (HidUsage::Y, HidValue::Number { raw: Some(_), .. }) if field.link == link => coordinates |= 2,
            (usage, HidValue::Switch(active)) => {
                let shift = match usage {
                    HidUsage::Tip => 0,
                    HidUsage::InRange => 2,
                    HidUsage::Barrel => 4,
                    HidUsage::SecondaryBarrel => 6,
                    HidUsage::Invert => 8,
                    HidUsage::Eraser => 10,
                    _ => return None,
                };
                if field.link != link {
                    return None;
                }
                switches |= (1 | ((active as u16) << 1)) << shift;
            }
            _ => {}
        }
    }
    let in_range = switches & (3 << 2) == (3 << 2);
    let controls_down = switches & ((1 << 5) | (1 << 7) | (1 << 11)) != 0;
    (coordinates == 3 && in_range && !controls_down).then_some((Lane::Pen(report.device, link), switches))
}

fn sample_window(t: SessionTimeUs) -> i128 {
    (i128::from(t.0) * 60).div_euclid(1_000_000)
}

#[cfg(test)]
mod tests {
    use super::{super::{PhysicalHeld, test_support::{hook_pointer, observe}}, *};

    /// `WM_MOUSEMOVE` and `WM_LBUTTONDOWN` of the pointer hook.
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;

    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Retained(i64),
        Thinned(i64),
    }

    fn outcome(sampled: Sampled) -> Outcome {
        match sampled {
            Sampled::Retained(input) => Outcome::Retained(input.receipt().0),
            Sampled::Thinned(input) => Outcome::Thinned(input.receipt().0),
            Sampled::Dropped(_) => panic!("dropped"),
        }
    }

    /// Pushes hook records `(message, at)` and returns what each push resolved.
    fn sample(records: &[(u32, i64)]) -> (MotionSampler, Vec<Vec<Outcome>>) {
        let (mut sampler, mut held) = (MotionSampler::default(), PhysicalHeld::default());
        let resolved = records.iter().map(|&(message, at)| {
            let mut out = Vec::new();
            sampler.push(observe(&mut held, hook_pointer(message, 0), at, None), |sampled| out.push(outcome(sampled)));
            out
        }).collect();
        (sampler, resolved)
    }

    fn advance(sampler: &mut MotionSampler, bound: i64) -> Vec<Outcome> {
        let mut out = Vec::new();
        sampler.advance(SessionTimeUs(bound), |sampled| out.push(outcome(sampled)));
        out
    }

    #[test]
    fn full_motion_prefix_preserves_survivors_and_the_new_button() {
        let mut sampler = MotionSampler::default();
        let mut held = PhysicalHeld::default();
        for at in 0..MAX_PENDING as i64 {
            let input = observe(&mut held, hook_pointer(WM_MOUSEMOVE, 0), at, None);
            sampler.prefix.push_back(Slot { input, pending: (at == 0).then_some(Lane::Pointer), thinned: false });
        }
        sampler.movement.insert(Lane::Pointer, Movement { at: SessionTimeUs(0), switches: 0 });
        let button = observe(&mut held, hook_pointer(WM_LBUTTONDOWN, 0), MAX_PENDING as i64, None);
        let mut events = Vec::new();
        sampler.push(button, |sample| events.push(match sample {
            Sampled::Dropped(row) => (true, row.receipt().0),
            Sampled::Retained(row) => (false, row.receipt().0),
            Sampled::Thinned(_) => panic!("unexpected thinning"),
        }));
        assert_eq!(events[0], (true, 0));
        assert!(events[1..].iter().copied().eq((1..=MAX_PENDING as i64).map(|at| (false, at))));
        assert!(sampler.unresolved_before().is_none());
    }

    #[test]
    fn motion_thinning() {
        use Outcome::{Retained, Thinned};
        // The first sample goes at once; the latest of each 1/60 s window is kept.
        // Window 0 ends at 16 666 µs.
        let moves = [(WM_MOUSEMOVE, 0), (WM_MOUSEMOVE, 1_000), (WM_MOUSEMOVE, 16_666), (WM_MOUSEMOVE, 16_667)];
        let (mut sampler, resolved) = sample(&moves);
        assert_eq!(resolved, [vec![Retained(0)], vec![], vec![Thinned(1_000)], vec![Retained(16_666)]]);
        // The pending sample closes after 16 667 µs idle, not before.
        assert!(advance(&mut sampler, 16_667 + 16_666).is_empty());
        assert_eq!(advance(&mut sampler, 16_667 + 16_667), [Retained(16_667)]);

        // Windows floor below zero: -16 666 and -1 share one, 0 starts the next.
        let moves = [(WM_MOUSEMOVE, -20_000), (WM_MOUSEMOVE, -16_666), (WM_MOUSEMOVE, -1), (WM_MOUSEMOVE, 0)];
        let (_, resolved) = sample(&moves);
        assert_eq!(resolved, [vec![Retained(-20_000)], vec![], vec![Thinned(-16_666)], vec![Retained(-1)]]);

        // Motion while a button is held is never thinned or withheld.
        let moves = [(WM_LBUTTONDOWN, 0), (WM_MOUSEMOVE, 1_000), (WM_MOUSEMOVE, 2_000), (WM_MOUSEMOVE, 3_000)];
        let (_, resolved) = sample(&moves);
        assert_eq!(resolved, [vec![Retained(0)], vec![Retained(1_000)], vec![Retained(2_000)], vec![Retained(3_000)]]);
    }
}
