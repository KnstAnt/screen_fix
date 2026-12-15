use std::collections::{BTreeSet, VecDeque};

use crate::{
    protocol::{MessageTickMs, SessionTimeUs, ipc::InputSample},
    util::raise,
};

use super::{Action, HeldInput, HeldSynchronization, Modifier, held::{HeldIdentity, Holding, compatible, modifier_bit}};

const ASSOCIATION_US: i64 = 70_000;
const RAW_ONLY_ASSOCIATION_US: u64 = 20_000;
const MAX_CONTROL_WAIT_US: i64 = 200_000;
const PREFIX_WAIT_US: i64 = 120_000;
const COARSE_DISTANCE_MS: u32 = 16;
const MAX_PREFIX: usize = 1_024;
// Confirmations cover the same unresolved physical prefix as staged keys.
const MAX_NOTICES: usize = MAX_PREFIX;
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

/// The key and message tick of a Recorder hotkey that the control owner
/// confirmed; the receiver associates it with the matching raw key press.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlNotice {
    pub virtual_key: u16,
    pub message_tick: MessageTickMs,
}

struct Confirmation {
    notice: ControlNotice,
    at: SessionTimeUs,
}

pub(crate) struct ControlChords {
    keys: [u16; 4],
    pending: VecDeque<Staged>,
    confirmations: VecDeque<Confirmation>,
    consumed: BTreeSet<HeldIdentity>,
    bound: Option<SessionTimeUs>,
    lost_through: Option<SessionTimeUs>,
    start_chord: bool,
    startup_changes: u8,
}

impl ControlChords {
    pub fn new(keys: [u16; 4]) -> Self {
        Self {
            keys, pending: VecDeque::new(), confirmations: VecDeque::new(), consumed: BTreeSet::new(),
            bound: None, lost_through: None, start_chord: false, startup_changes: 0,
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

    pub fn confirm(&mut self, notice: ControlNotice, at: SessionTimeUs) {
        if self.confirmations.len() == MAX_NOTICES && let Some(expired) = self.confirmations.pop_front() {
            self.note_loss(expired.at);
        }
        self.confirmations.push_back(Confirmation { notice, at });
    }

    pub fn note_loss(&mut self, through: SessionTimeUs) {
        raise(&mut self.lost_through, through);
    }

    pub fn progress(&mut self, bound: SessionTimeUs) {
        raise(&mut self.bound, bound);
    }

    pub fn local_before(&self) -> Option<SessionTimeUs> {
        let native = self.bound?;
        [Some(native), self.pending.front().map(|slot| slot.input.receipt()),
            self.confirmations.front().map(|notice| notice.at)].into_iter().flatten().min()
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
        self.confirmations.retain(|confirmation| confirmation.at > through);
    }

    pub fn release(
        &mut self, input_before: Option<SessionTimeUs>, now: SessionTimeUs, closing: bool,
    ) -> impl Iterator<Item = ClassifiedControlInput> + '_ {
        self.associate(input_before, closing);
        std::iter::from_fn(move || {
            let disposition = self.decision(self.pending.front()?, input_before, now, closing)?;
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

    fn decision(
        &self, front: &Staged, input_before: Option<SessionTimeUs>, now: SessionTimeUs, closing: bool,
    ) -> Option<ControlDisposition> {
        if let Some(disposition) = front.disposition {
            return Some(disposition);
        }
        if front.input.edge.is_some_and(|edge| self.consumed.iter().any(|held| compatible(*held, edge.identity))) {
            return Some(ControlDisposition::Recorder);
        }
        let Action::Key(key) = front.input.first().action else {
            return Some(ControlDisposition::Application);
        };
        let modifier_prefix = key.modifier.is_some_and(is_chord_modifier);
        if !modifier_prefix && !self.keys.contains(&key.virtual_key) {
            return Some(ControlDisposition::Application);
        }
        let at = front.input.receipt();
        let wait = if modifier_prefix { PREFIX_WAIT_US } else { ASSOCIATION_US };
        let until = SessionTimeUs(at.0.saturating_add(wait));
        let timed_out = now.0.saturating_sub(at.0) >= MAX_CONTROL_WAIT_US;
        let decidable = input_before.is_some_and(|bound| bound > until) && self.bound.is_some_and(|bound| bound > until);
        if self.lost_through.is_some_and(|loss| at.0.saturating_sub(ASSOCIATION_US) <= loss.0)
            && (decidable || timed_out || closing)
        {
            return Some(ControlDisposition::Uncertain);
        }
        let awaiting_confirmation = self.confirmations.iter().any(|notice| {
            eligible(&front.input, notice) || modifier_prefix
                && self.pending.iter().skip(1).take_while(|slot| !ordinary_use(&slot.input, &self.keys))
                    .any(|slot| eligible(&slot.input, notice))
        });
        if awaiting_confirmation {
            return (timed_out || closing).then_some(ControlDisposition::Uncertain);
        }
        if modifier_prefix {
            for slot in self.pending.iter().skip(1) {
                if recorder_key_down(&slot.input, &self.keys) {
                    break;
                }
                if ordinary_use(&slot.input, &self.keys) {
                    return Some(ControlDisposition::Application);
                }
            }
        }
        if decidable {
            return Some(ControlDisposition::Application);
        }
        if timed_out || closing {
            return Some(ControlDisposition::Uncertain);
        }
        None
    }

    fn associate(&mut self, input_before: Option<SessionTimeUs>, closing: bool) {
        while let Some(confirmation) = self.confirmations.front() {
            if closing && input_before.is_some_and(|cutoff| confirmation.at > cutoff) {
                break;
            }
            let end = SessionTimeUs(confirmation.at.0.saturating_add(ASSOCIATION_US));
            if !closing && input_before.is_none_or(|bound| bound <= end) {
                break;
            }
            let Some(confirmation) = self.confirmations.pop_front() else { break };
            let mut candidates = self.pending.iter_mut().enumerate()
                .filter(|(_, slot)| slot.disposition.is_none() && eligible(&slot.input, &confirmation))
                .peekable();
            let Some((key_index, first)) = candidates.next() else { continue };
            let lost = self.lost_through.is_some_and(|loss| confirmation.at.0.saturating_sub(ASSOCIATION_US) <= loss.0);
            if lost || candidates.peek().is_some() {
                first.disposition = Some(ControlDisposition::Uncertain);
                for (_, slot) in candidates {
                    slot.disposition = Some(ControlDisposition::Uncertain);
                }
                continue;
            }
            let modifiers = definite_modifiers(first.input.held.modifiers);
            first.disposition = Some(ControlDisposition::Recorder);
            first.boundary = Some(ControlBoundary { at: confirmation.at, modifiers });
            // Only the current modifier holdings before the triggering down
            // can be exclusively control-owned. Ordinary use stops the search.
            let mut open = modifiers;
            for slot in self.pending.range_mut(..key_index).rev() {
                if ordinary_use(&slot.input, &self.keys) {
                    break;
                }
                if let Some(edge) = slot.input.edge && let Some(modifier) = modifier_of(edge.identity) {
                    let bit = modifier_bit(modifier);
                    if open & bit != 0 {
                        if edge.down && slot.disposition.is_none() {
                            slot.disposition = Some(ControlDisposition::Recorder);
                        }
                        open &= !bit;
                    }
                }
            }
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

fn eligible(input: &HeldInput, confirmation: &Confirmation) -> bool {
    let correlated = &input.normalized.correlated;
    let Action::Key(key) = correlated.first.action else { return false };
    if !key.down || key.virtual_key != confirmation.notice.virtual_key {
        return false;
    }
    let distance = input.receipt().0.abs_diff(confirmation.at.0);
    if distance > ASSOCIATION_US as u64 {
        return false;
    }
    let hook_tick = correlated.slots().find_map(|slot| {
        matches!(slot.packet.sample, InputSample::HookKey(_)).then_some(slot.packet.receipt.message_tick_ms).flatten()
    });
    let tick = hook_tick.or(correlated.first.packet.receipt.message_tick_ms);
    tick.map_or(distance <= RAW_ONLY_ASSOCIATION_US, |tick| {
        tick_distance(tick, confirmation.notice.message_tick) <= COARSE_DISTANCE_MS
    })
}

fn tick_distance(left: MessageTickMs, right: MessageTickMs) -> u32 {
    (left.0.wrapping_sub(right.0) as i32).unsigned_abs()
}

fn recorder_key_down(input: &HeldInput, keys: &[u16; 4]) -> bool {
    matches!(input.first().action, Action::Key(key) if key.down && keys.contains(&key.virtual_key))
}

fn ordinary_use(input: &HeldInput, keys: &[u16; 4]) -> bool {
    match input.first().action {
        Action::Key(key) => key.down && key.modifier.is_none() && !keys.contains(&key.virtual_key),
        Action::Button { down, .. } => down,
        Action::Wheel { .. } => true,
        _ => false,
    }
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

    fn confirm(chords: &mut ControlChords, key_at: i64, at: i64) {
        let message_tick = MessageTickMs(TICK + u32::try_from(key_at / 1_000).expect("a small receipt"));
        chords.confirm(ControlNotice { virtual_key: F12, message_tick }, SessionTimeUs(at));
    }

    fn release(chords: &mut ControlChords, input_before: Option<i64>, now: i64) -> Vec<ControlDisposition> {
        chords.release(input_before.map(SessionTimeUs), SessionTimeUs(now), false)
            .map(|classified| classified.disposition).collect()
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
        assert!(chords.lost_through.is_none());
        let retained = chords.release(None, SessionTimeUs(2_000), true);
        assert!(retained.map(|row| row.input.receipt().0).eq(2..MAX_PREFIX as i64 + 2));
    }

    #[test]
    fn ambiguous_confirmation_marks_every_matching_down_only() {
        let mut chords = staged(&[
            (F12, 0x58, false, 1_000), (F12, 0x58, true, 2_000),
            (F12, 0x58, false, 3_000), (F12, 0x58, true, 4_000),
            (F12, 0x58, false, 5_000), (C.0, C.1, false, 6_000),
        ]);
        confirm(&mut chords, 3_000, 7_000);
        chords.progress(SessionTimeUs(300_000));
        assert_eq!(release(&mut chords, Some(300_000), 300_000),
            [Uncertain, Application, Uncertain, Application, Uncertain, Application]);
    }

    #[test]
    fn notice_pressure_marks_expired_confirmations_uncertain() {
        let mut chords = staged(&[
            (CTRL.0, CTRL.1, false, 990_000), (F12, 0x58, false, 1_000_000),
        ]);
        for i in 0..MAX_NOTICES as i64 {
            confirm(&mut chords, i * 100, i * 100 + 10);
        }
        confirm(&mut chords, 1_000_000, 1_002_000);
        assert_eq!(chords.lost_through, Some(SessionTimeUs(10)));
        assert_eq!(chords.confirmations.len(), MAX_NOTICES);
        assert_eq!(chords.confirmations.front().unwrap().at, SessionTimeUs(110));
        chords.progress(SessionTimeUs(1_300_000));
        assert_eq!(release(&mut chords, Some(1_300_000), 1_300_000), vec![Recorder, Recorder]);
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
        assert_eq!(release(&mut chords, Some(150_000), 150_000), [Application; 6]);
    }

    #[test]
    fn hotkey_chords() {
        let end = 1_000_000;
        // A confirmed Ctrl+F12: the chord, its prefix and both consumed releases go
        // to the Recorder; a later unrelated key is not swallowed.
        let mut chords = staged(&[
            (CTRL.0, CTRL.1, false, 0), (F12, 0x58, false, 10_000), (F12, 0x58, true, 50_000),
            (CTRL.0, CTRL.1, true, 60_000), (C.0, C.1, false, 70_000),
        ]);
        confirm(&mut chords, 10_000, 12_000);
        chords.progress(SessionTimeUs(end));
        let classified: Vec<_> = chords.release(Some(SessionTimeUs(end)), SessionTimeUs(end), false).collect();
        assert_eq!(classified.iter().map(|item| item.disposition).collect::<Vec<_>>(),
            [Recorder, Recorder, Recorder, Recorder, Application]);
        assert!(classified[1].boundary.is_some_and(|boundary|
            boundary.at == SessionTimeUs(12_000) && boundary.modifiers == modifier_bit(Modifier::LeftCtrl)));

        // A Ctrl prefix resolved by ordinary use belongs to the application.
        let mut chords = staged(&[(CTRL.0, CTRL.1, false, 0), (C.0, C.1, false, 10_000)]);
        chords.progress(SessionTimeUs(end));
        assert_eq!(release(&mut chords, Some(end), end), [Application, Application]);

        // A loss within the association window makes even a confirmed chord uncertain.
        let mut chords = staged(&[(CTRL.0, CTRL.1, false, 0), (F12, 0x58, false, 10_000)]);
        confirm(&mut chords, 10_000, 12_000);
        chords.note_loss(SessionTimeUs(5_000));
        chords.progress(SessionTimeUs(end));
        assert_eq!(release(&mut chords, Some(end), end), [Uncertain, Uncertain]);

        // A loss observed while paused must still protect nearby physical
        // releases after reopening without assuming a confirmed Resume.
        let mut chords = staged(&[(F12, 0x58, true, 10_000)]);
        chords.note_loss(SessionTimeUs(5_000));
        chords.reopen(false);
        chords.progress(SessionTimeUs(end));
        assert_eq!(release(&mut chords, Some(end), end), [Uncertain]);

        // A hotkey awaiting its confirmation is uncertain after 200 ms, not before.
        let mut chords = staged(&[(F12, 0x58, false, 0)]);
        confirm(&mut chords, 0, 5_000);
        assert!(release(&mut chords, None, 199_999).is_empty());
        assert_eq!(release(&mut chords, None, 200_000), [Uncertain]);
    }
}
