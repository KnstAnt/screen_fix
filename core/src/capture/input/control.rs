use std::collections::{BTreeSet, VecDeque};

use crate::protocol::SessionTimeUs;

use super::{Action, HeldInput, HeldSynchronization, Modifier, held::{HeldIdentity, Holding, compatible, modifier_bit}};

const MAX_PREFIX: usize = 1_024;
const MAX_CONSUMED: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlDisposition {
    Application,
    Recorder,
    Uncertain,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlBoundary {
    pub at: SessionTimeUs,
    pub modifiers: u8,
}

pub(crate) struct ClassifiedControlInput {
    pub input: HeldInput,
    pub disposition: ControlDisposition,
    pub boundary: Option<ControlBoundary>,
}

struct Staged {
    input: HeldInput,
    disposition: Option<ControlDisposition>,
    boundary: Option<ControlBoundary>,
}

pub(crate) struct ControlChords {
    keys: [u16; 4],
    pending: VecDeque<Staged>,
    consumed: BTreeSet<HeldIdentity>,
    bound: Option<SessionTimeUs>,
    start_chord: bool,
    startup_changes: u8,
}

impl ControlChords {
    pub fn new(keys: [u16; 4]) -> Self {
        Self {
            keys, pending: VecDeque::new(), consumed: BTreeSet::new(),
            bound: None, start_chord: false, startup_changes: 0,
        }
    }

    pub fn note_startup_change(&mut self, modifier: Modifier) {
        self.startup_changes |= modifier_bit(modifier);
    }

    pub fn reopen(&mut self, hotkey: bool) {
        self.startup_changes = 0;
        self.start_chord = hotkey;
    }

    pub fn start_chord(&mut self) {
        self.start_chord = true;
    }

    pub fn omitted_from_sync(&mut self, state: HeldSynchronization) -> u8 {
        let mut omit = 0;
        for consumed in &self.consumed {
            omit |= modifier_of(*consumed).map_or(0, modifier_bit);
        }
        if std::mem::take(&mut self.start_chord) {
            let bootstrap = state.modifiers & chord_modifiers() & !self.startup_changes;
            for modifier in control_modifiers() {
                if bootstrap & modifier_bit(modifier) != 0 {
                    self.consume_modifier(modifier);
                }
            }
            omit |= bootstrap;
        }
        omit
    }

    pub fn note_loss(&mut self, through: SessionTimeUs) {
        for slot in self.pending.iter_mut().take_while(|slot| slot.input.receipt() <= through) {
            if possible_prefix(&slot.input) && slot.disposition.is_none() {
                slot.disposition = Some(ControlDisposition::Uncertain);
            }
        }
    }

    pub fn progress(&mut self, bound: SessionTimeUs) {
        crate::util::raise(&mut self.bound, bound);
    }

    pub fn local_before(&self) -> Option<SessionTimeUs> {
        let native = self.bound?;
        Some(self.pending.front().map_or(native, |slot| native.min(slot.input.receipt())))
    }

    /// Return the displaced input for release of its private reservations.
    pub fn stage(&mut self, input: HeldInput) -> Option<HeldInput> {
        let displaced = if self.pending.len() == MAX_PREFIX { self.pending.pop_front() } else { None };
        self.pending.push_back(Staged { input, disposition: None, boundary: None });
        displaced.map(|slot| slot.input)
    }

    pub fn close_interval(&mut self, through: SessionTimeUs) {
        self.note_loss(through);
        self.consumed.clear();
    }

    pub fn release(&mut self, closing: bool) -> impl Iterator<Item = ClassifiedControlInput> + '_ {
        std::iter::from_fn(move || {
            self.resolve_action();
            let front = self.pending.front()?;
            let disposition = if let Some(disposition) = front.disposition {
                disposition
            } else if front.input.edge.is_some_and(|edge| self.consumed.iter().any(|id| compatible(*id, edge.identity))) {
                ControlDisposition::Recorder
            } else if possible_prefix(&front.input) {
                closing.then_some(ControlDisposition::Uncertain)?
            } else {
                ControlDisposition::Application
            };
            let slot = self.pending.pop_front()?;
            if disposition == ControlDisposition::Recorder {
                if let Some(boundary) = slot.boundary {
                    for modifier in control_modifiers() {
                        if boundary.modifiers & modifier_bit(modifier) != 0 {
                            self.consume_modifier(modifier);
                        }
                    }
                }
                self.consume_edge(&slot.input);
            }
            Some(ClassifiedControlInput { input: slot.input, disposition, boundary: slot.boundary })
        })
    }

    fn resolve_action(&mut self) {
        let Some(head) = self.pending.front() else { return };
        if head.disposition.is_some() || head.input.edge.is_some_and(|edge|
            self.consumed.iter().any(|id| compatible(*id,edge.identity))) { return; }
        let Some(i) = self.pending.iter().position(|s| !possible_prefix(&s.input)) else { return };
        let trigger = &self.pending[i].input;
        let bits = trigger.held.modifiers;
        let command = recorder_key_down(trigger,&self.keys) && !trigger.held.alt_gr
            && definite_modifiers(bits) == bits && bits.count_ones() == 2;
        if command {
            let at = trigger.receipt();
            self.pending[i].boundary = Some(ControlBoundary { at, modifiers: bits });
            self.pending[i].disposition = Some(ControlDisposition::Recorder);
        }
        for item in self.pending.iter_mut().take(i) {
            item.disposition = Some(if command { ControlDisposition::Recorder }
                else { ControlDisposition::Application });
        }
    }

    fn consume_modifier(&mut self, modifier: Modifier) {
        if self.consumed.len() >= MAX_CONSUMED
            || self.consumed.iter().any(|held| modifier_of(*held) == Some(modifier))
        {
            return;
        }
        self.consumed.insert(HeldIdentity { device: None, holding: Holding::Key {
            vk: modifier.vk(), scan: None, modifier: Some(modifier),
        } });
    }

    fn consume_edge(&mut self, input: &HeldInput) {
        let Some(edge) = input.edge else { return };
        if !edge.down {
            let mut eligible = self.consumed.iter().filter(|held| compatible(**held, edge.identity)).copied();
            if let Some(held) = eligible.next() && eligible.next().is_none() {
                self.consumed.remove(&held);
            }
        } else if self.consumed.len() < MAX_CONSUMED
            && !self.consumed.iter().any(|held| compatible(*held, edge.identity))
        {
            self.consumed.insert(edge.identity);
        }
    }
}

fn possible_prefix(input: &HeldInput) -> bool {
    matches!(input.first().action, Action::Key(k) if k.down && k.modifier.is_some_and(is_chord_modifier))
}

fn recorder_key_down(input: &HeldInput, keys: &[u16; 4]) -> bool {
    matches!(input.first().action, Action::Key(key) if key.down && keys.contains(&key.virtual_key))
}

pub(crate) fn modifier_of(identity: HeldIdentity) -> Option<Modifier> {
    match identity.holding {
        Holding::Key { modifier, .. } => modifier,
        _ => None,
    }
}

fn is_chord_modifier(modifier: Modifier) -> bool { control_modifiers().contains(&modifier) }

fn control_modifiers() -> [Modifier; 4] {
    [Modifier::LeftCtrl, Modifier::RightCtrl, Modifier::LeftAlt, Modifier::RightAlt]
}

fn chord_modifiers() -> u8 {
    control_modifiers().into_iter().fold(0, |mask, modifier| mask | modifier_bit(modifier))
}

fn definite_modifiers(held: u8) -> u8 {
    let ctrl = held & (modifier_bit(Modifier::LeftCtrl) | modifier_bit(Modifier::RightCtrl));
    let alt = held & (modifier_bit(Modifier::LeftAlt) | modifier_bit(Modifier::RightAlt));
    let ctrl = if ctrl.count_ones() == 1 { ctrl } else { 0 };
    let alt = if alt.count_ones() == 1 { alt } else { 0 };
    ctrl | alt
}

#[cfg(test)]
mod tests {
    use super::{super::{PhysicalHeld, normalize::LLKHF_UP, test_support::{hook_key, observe}}, *};

    use ControlDisposition::{Application, Recorder, Uncertain};

    /// The Recorder hotkeys F9–F12; F12 has scan 0x58.
    const KEYS: [u16; 4] = [0x78, 0x79, 0x7a, 0x7b];
    const F12: u16 = 0x7b;
    const TICK: u32 = 1_000;

    /// Stages hook keys `(vk, scan, up, at)` through one held state; the key tick
    /// equals `TICK` at receipt 0 and advances with it.
    fn staged(keys: &[(u16, u32, bool, i64)]) -> ControlChords {
        let mut chords = ControlChords::new(KEYS);
        let mut held = PhysicalHeld::default();
        for &(vk, scan, up, at) in keys {
            let flags = if up { LLKHF_UP } else { 0 };
            let tick = TICK + u32::try_from(at / 1_000).expect("a small receipt");
            assert!(chords.stage(observe(&mut held, hook_key(u32::from(vk), scan, flags), at, Some(tick))).is_none());
        }
        chords
    }

    const CTRL: (u16, u32) = (0xa2, 0x1d);
    const C: (u16, u32) = (0x43, 0x2e);

    #[test]
    fn full_prefix_displaces_only_the_oldest_inputs() {
        let mut chords = ControlChords::new(KEYS);
        let mut held = PhysicalHeld::default();
        for at in 0..MAX_PREFIX as i64 + 2 {
            let input = observe(&mut held, hook_key(u32::from(C.0), C.1, 0), at, None);
            let displaced = chords.stage(input);
            assert_eq!(displaced.map(|row| row.receipt().0),
                (at >= MAX_PREFIX as i64).then_some(at - MAX_PREFIX as i64));
        }
        let retained = chords.release(true);
        assert!(retained.map(|row| row.input.receipt().0).eq(2..MAX_PREFIX as i64 + 2));
    }

    #[test]
    fn r17_action_fast_control_no_notice() {
        let mut chords = staged(&[(CTRL.0, CTRL.1, false, 0), (0xa4, 0x38, false, 1),
            (F12, 0x58, false, 2), (F12, 0x58, true, 3), (0xa4, 0x38, true, 4),
            (CTRL.0, CTRL.1, true, 5), (C.0,C.1,false,6)]);
        let rows: Vec<_> = chords.release(false).collect();
        assert_eq!(rows.iter().map(|r| r.disposition).collect::<Vec<_>>(),
            [Recorder, Recorder, Recorder, Recorder, Recorder, Recorder, Application]);
        assert_eq!(rows[2].boundary.unwrap().at, SessionTimeUs(2));
    }

    #[test]
    fn r17_action_lone_modifier_at_close_and_loss() {
        for closing in [false, true] {
            let mut chords = staged(&[(CTRL.0,CTRL.1,false,0)]);
            assert!(chords.release(false).next().is_none());
            if !closing { chords.note_loss(SessionTimeUs(1)); }
            assert_eq!(chords.release(closing).next().unwrap().disposition, Uncertain);
        }
    }

    #[test]
    fn ordinary_altgr_use_survives_control_matching() {
        let mut held = PhysicalHeld::default();
        let mut chords = ControlChords::new(KEYS);
        const EXTENDED: u32 = 0x01;
        for (vk, scan, flags, at) in [
            (0xa2, 0x21d, 0, 0), (0xa5, 0x38, EXTENDED, 1_000),
            (0x43, 0x2e, 0, 2_000), (0x43, 0x2e, LLKHF_UP, 3_000),
            (0xa5, 0x38, EXTENDED | LLKHF_UP, 4_000), (0xa2, 0x21d, LLKHF_UP, 5_000),
        ] {
            let input = observe(&mut held, hook_key(vk, scan, flags), at, None);
            if vk == 0x43 { assert!(input.held.alt_gr); }
            assert!(chords.stage(input).is_none());
        }
        chords.progress(SessionTimeUs(150_000));
        assert_eq!(chords.release(false).map(|row| row.disposition).collect::<Vec<_>>(), [Application; 6]);
    }

    #[test]
    fn hotkey_chords() {
        for vk in [C.0, F12] {
            let mut chords = staged(&[(CTRL.0, CTRL.1, false, 0), (vk, 0x58, false, 1)]);
            assert_eq!(chords.release(false).map(|row| row.disposition).collect::<Vec<_>>(),
                [Application, Application]);
        }
    }
}
