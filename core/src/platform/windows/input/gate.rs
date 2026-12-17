//! Ordered input publication. Windows approval and focus are evaluated
//! against the private receipt proof before any per-input payload is built.

use std::{collections::{BTreeMap, BTreeSet, VecDeque}, ops::ControlFlow};

use serde_json::{Value, json};

use crate::{
    devlog::devlog,
    capture::{
        context::{ControllerHint, TextTarget},
        observation::ProvisionalInputKind,
        input::{
            Action, Button, ClassifiedControlInput, ControlDisposition, CorrelatedInput, Correlation, HeldBoundary, HeldIdentity,
            SyntheticHeldEdge, HeldInput, Holding, InputOrigin, Key, PendingInput, PenPromotion, PublishedHeld, ScanCode,
            VK_PACKET, buttons_in, has_promotion, injected_hook, modifier_bit, modifier_of, modifiers_in,
        },
    },
    package::{
        diagnostics::Failure,
        journal::HealthRecord,
        outcome::{HealthKind, LossCount, LossEvidence, LossProducer, LossReason, LossScope, SuppressionClass},
        row::RowEnvelope,
    },
    protocol::{
        DeviceId, Evidence, FocusGeneration, QpcTick, RecordTime,
        SessionTimeUs, UnavailableReason,
        ipc::{
            DeviceDescriptor, ForegroundAtReceipt, HidReport, HidReportResult, HidUsage, HidValue, InputSample,
            MAX_INPUT_DEVICES, OptionalCollection, Producer, elevated::VisitBinding,
        },
    },
    platform::windows::controller::Receipt,
};

use super::super::{ProbeError, clock, unavailable, context::{ConfirmedText, Context, HookReceipt, ImeState, ReceiptFocus, Visit}};
use crate::capture::input::{
    blind::Blinds, hid::{self, HidPublication}, loss::{is_key, record_loss},
    publication::{ModifierKnowledge, MotionCounts, Outcomes, per_second},
};
use super::{
    provisional::ProvisionalRequests, text::{ImeRun, ImeRuns, KeyboardText, TextCommit, TextOrigin, TextStatus, Typing, text_key},
    writer::InputWriter,
};

const MAX_SLOTS: usize = 1024;
/// Confirmed text commits awaiting their place in the input order.
const MAX_CONFIRMED_TEXT: usize = 16;
const MAX_WAIT_US: i64 = 500_000;
/// Completed redacted visits kept apart; later ones merge into one unknown visit.
const MAX_COMPLETED_REDACTIONS: usize = 64;
/// A text key this long after the previous one of its visit starts a new burst.
const TEXT_BURST_US: i64 = 500_000;

pub(super) struct Gate {
    slots: VecDeque<Slot>,
    held: PublishedHeld,
    modifier_knowledge: ModifierKnowledge,
    hid: HidPublication,
    pen: PenEvidence,
    reference_key: Option<[u8; 32]>,
    touchpads: TouchpadInventory,
    redactions: Redactions,
    motion: Option<MotionCounts>,
    // Close published holds at the first loss. Resynchronize after the last.
    overflow: bool,
    active_key_visit: Option<VisitKey>,
    keyboard_text: KeyboardText,
    last_text_key: Option<(VisitKey, SessionTimeUs)>,
    confirmed_text: VecDeque<(SessionTimeUs, ConfirmedText)>,
    /// The unresolved IME composition run (INP-3).
    ime_runs: ImeRuns,
    outcomes: Outcomes,
    /// Controller processes running at start (CTX-12), the injector hints of
    /// every injected row (INP-7).
    injector_hints: Vec<ControllerHint>,
    suppression_log: SuppressionLog,
}

/// Pending runtime health conditions; each kind is rare.
const MAX_PENDING_HEALTH: usize = 32;

enum Slot {
    Input(ClassifiedControlInput),
    Synchronization {
        at: SessionTimeUs, visit: Visit, held_modifiers: u8, released_modifiers: u8, edges: Vec<SyntheticHeldEdge>,
    },
    Boundary { at: SessionTimeUs, kind: HeldBoundary, selection: Selection },
}

#[derive(Clone, Copy)]
pub(super) enum Selection {
    All,
    KeyVisit,
    Removed(crate::protocol::DeviceId),
    PenDevice(crate::protocol::DeviceId),
    Modifiers(u8),
}

impl Selection {
    fn contains(self, held: HeldIdentity) -> bool {
        match self {
            Self::All => true,
            // A change of keyboard focus does not end a mouse drag.
            Self::KeyVisit => !matches!(held.holding, Holding::Button { .. }),
            Self::Removed(id) => held.device.is_none_or(|device| device == id),
            Self::PenDevice(id) => held.device == Some(id)
                && matches!(held.holding, Holding::PenTip { .. }),
            Self::Modifiers(bits) => modifier_of(held).is_some_and(|modifier| bits & modifier_bit(modifier) != 0),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VisitKey {
    proof: ForegroundAtReceipt,
    generation: Option<FocusGeneration>,
}

/// The receipt approval of an input row, or the class that suppresses it.
type Approval = Result<(ForegroundAtReceipt, ReceiptFocus), SuppressionClass>;

/// What the front slot of the queue can do now.
enum Front {
    /// The slot waits for more approval, focus or IME evidence.
    Wait,
    /// The slot is decided now; an input slot with this approval. `cause`
    /// explains an `ApprovalUnknown` in the development log only.
    Publish { approval: Approval, ime: ImeState, into_redaction: bool, cause: Option<UnknownCause> },
}

struct RedactedVisit {
    start: Option<SessionTimeUs>,
    end: Option<SessionTimeUs>,
    count: u64,
}

/// Key counts of password and possibly sensitive field visits: the open
/// visit, and the completed ones awaiting their `redacted` rows.
struct Redactions {
    open: Option<RedactedVisit>,
    completed: VecDeque<RedactedVisit>,
}

impl Redactions {
    fn new() -> Self {
        Self { open: None, completed: VecDeque::with_capacity(MAX_COMPLETED_REDACTIONS) }
    }

    fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// A key down of a redacted visit that started at `start`.
    fn count_key(&mut self, start: Option<SessionTimeUs>) {
        let visit = self.open.get_or_insert(RedactedVisit { start, end: None, count: 0 });
        visit.count = visit.count.saturating_add(1);
    }

    /// A suppressed key joins the open visit; false without one.
    fn join_open(&mut self) -> bool {
        let Some(visit) = &mut self.open else { return false };
        visit.count = visit.count.saturating_add(1);
        true
    }

    /// End the open visit at `end`. True when the completed queue was full,
    /// so the visit merged into the last one as a visit of unknown bounds.
    fn finish(&mut self, end: Option<SessionTimeUs>) -> bool {
        let Some(mut visit) = self.open.take() else { return false };
        visit.end = end.filter(|end| visit.start.is_none_or(|start| *end >= start));
        if self.completed.len() == MAX_COMPLETED_REDACTIONS {
            // Preserve only a combined unknown visit when the private
            // aggregate queue cannot retain individual visit boundaries.
            if let Some(last) = self.completed.back_mut() {
                last.start = None;
                last.end = None;
                last.count = last.count.saturating_add(visit.count);
            }
            true
        } else {
            self.completed.push_back(visit);
            false
        }
    }
}

/// The active touchpads, which witness the contact of a null-device pointer row.
#[derive(Default)]
struct TouchpadInventory {
    devices: BTreeSet<DeviceId>,
    uncertain: bool,
}

impl TouchpadInventory {
    fn note(&mut self, descriptor: &DeviceDescriptor) {
        if descriptor.kind.hid_usage() == Some(OptionalCollection::Touchpad.usage()) {
            if self.devices.len() == MAX_INPUT_DEVICES && !self.devices.contains(&descriptor.id) {
                self.uncertain = true;
            } else {
                self.devices.insert(descriptor.id);
            }
        }
    }

    fn forget(&mut self, device: DeviceId) {
        self.devices.remove(&device);
    }

    fn mark_uncertain(&mut self) {
        self.uncertain = true;
    }

    fn reset(&mut self) {
        self.devices.clear();
        self.uncertain = false;
    }

    /// The only touchpad, when the inventory is certain.
    fn sole(&self) -> Option<DeviceId> {
        (!self.uncertain && self.devices.len() == 1).then(|| self.devices.first().copied()).flatten()
    }
}

/// Pen evidence of the published reports, for the manifest's pen capture.
#[derive(Default)]
struct PenEvidence {
    observed: bool,
    pressure: bool,
}

impl PenEvidence {
    /// A published HID report: a pen report, and its normalized pressure.
    fn observe(&mut self, sample: &HidReport) {
        if sample.is_pen() && let HidReportResult::Report(report) = &sample.result {
            self.observed = true;
            self.pressure |= report.fields.as_slice().iter().any(|field| {
                field.usage == HidUsage::Pressure && matches!(field.value,
                    HidValue::Number { raw: Some(raw), spec } if hid::normalize(raw, spec.logical).is_some())
            });
        }
    }
}

/// An input row before its envelope, with what publication applies once
/// the row is submitted.
struct RowDraft {
    row: Value,
    /// The row may confirm a provisional still observation.
    permit_observation: bool,
    /// Whether this row changes published holdings and the pointer masks.
    publish_edge: bool,
    source_time: Option<SessionTimeUs>,
    /// The modifier knowledge after a key row, adopted once it is queued.
    modifier_knowledge: Option<ModifierKnowledge>,
    /// Text inferred from a key row, published after it.
    commits: Vec<TextCommit>,
    /// A touchpad report with an active contact.
    active_pad_contact: bool,
}

impl RowDraft {
    fn new(row: Value, first: &PendingInput) -> Self {
        Self {
            row, permit_observation: true, publish_edge: true, source_time: first.time.source_t_us,
            modifier_knowledge: None, commits: Vec::new(), active_pad_contact: false,
        }
    }
}

impl Gate {
    pub fn new(injector_hints: Vec<ControllerHint>) -> Self {
        Self {
            slots: VecDeque::with_capacity(MAX_SLOTS),
            hid: HidPublication::default(), pen: PenEvidence::default(),
            reference_key: reference_key(), touchpads: TouchpadInventory::default(),
            held: PublishedHeld::default(), modifier_knowledge: ModifierKnowledge::from_released(0),
            redactions: Redactions::new(),
            motion: None, overflow: false, active_key_visit: None,
            keyboard_text: KeyboardText::default(), last_text_key: None, confirmed_text: VecDeque::with_capacity(MAX_CONFIRMED_TEXT),
            ime_runs: ImeRuns::default(),
            outcomes: Outcomes::default(), injector_hints, suppression_log: SuppressionLog::default(),
        }
    }

    /// Record typed loss evidence for the input stream.
    pub fn note_loss(&mut self, evidence: LossEvidence) {
        self.outcomes.loss(evidence);
    }

    /// Synthetic held edges lost at `at`.
    fn note_edges_lost(&mut self, reason: LossReason, edges: usize, at: SessionTimeUs) {
        if let Some(count) = std::num::NonZeroU64::new(edges as u64) {
            self.note_loss(LossEvidence::ordinary(reason, None, count, at, at));
        }
    }

    /// Count a policy suppression of input items in the stream totals only.
    pub fn note_suppressed(&mut self, class: SuppressionClass, count: u64) {
        if count == 0 { return; }
        let total = self.outcomes.suppressed.entry(class).or_default();
        *total = total.saturating_add(count);
    }

    /// A suppression decided in publication order at `at`. Eligible classes
    /// are also counted in the `input_health` row of that second.
    fn suppress_at(&mut self, class: SuppressionClass, count: u64, at: SessionTimeUs) {
        if count == 0 { return; }
        self.note_suppressed(class, count);
        if per_second(class) {
            let total = MotionCounts::at(&mut self.motion, at).suppressed.entry(class).or_default();
            *total = total.saturating_add(count);
        }
    }

    /// An ongoing runtime input health condition. It is admitted in receipt
    /// order once every earlier record has been published.
    pub fn note_health(&mut self, kind: HealthKind, failure: Failure, detected: SessionTimeUs, first_affected: SessionTimeUs) {
        let health = HealthRecord {
            kind, failure, detected, first_affected: Some(first_affected), ongoing: true, monitor: None, count: None,
        };
        if self.outcomes.health.len() == MAX_PENDING_HEALTH { self.outcomes.health.remove(0); }
        self.outcomes.health.push(health);
    }

    /// Account each lost record once, by its producer and privacy class
    /// ([`record_loss`]). An ordinary range starts at `since` when the loss
    /// began earlier, such as at the last producer progress (§6.3).
    pub fn note_records_lost<'a>(
        &mut self, reason: LossReason, records: impl IntoIterator<Item = &'a PendingInput>,
        since: Option<SessionTimeUs>,
    ) {
        for record in records {
            let at = record.time.recv_t_us;
            let first = since.map_or(at, |since| since.min(at));
            let sample = &record.packet.sample;
            self.outcomes.loss(record_loss(reason, sample.producer(), is_key(sample), first, at));
        }
    }

    /// Admit pending outcomes to the journal. Ordinary losses wait until every
    /// record at or before their last receipt is published (`ready`). At a
    /// closing boundary (`closing`) every remaining loss is admitted: a range
    /// past the cutoff is clipped with an unknown count, and a loss wholly
    /// after the cutoff belongs to no admitted interval and is discarded.
    fn admit_outcomes(
        &mut self, ready: Option<SessionTimeUs>, closing: Option<SessionTimeUs>, receipt: Receipt,
        output: &mut InputWriter, blinds: &mut Blinds,
    ) -> Result<(), ProbeError> {
        for (class, count) in std::mem::take(&mut self.outcomes.suppressed) {
            output.record_suppressed(class, count);
        }
        // Blind intervals join the input stream (INP-13) at their end, raised to the published prefix.
        for blind in blinds.take_ready(ready, closing) {
            let at = output.raised(blind.end);
            let row = blind.row().map_err(|_| unavailable("Encode an input blind row"))?;
            output.submit_boundary(at, vec![row])?;
        }
        let health: Vec<_> = self.outcomes.health
            .extract_if(.., |record| closing.is_some() || ready.is_some_and(|ready| record.detected <= ready)).collect();
        for mut record in health {
            if let Some(cutoff) = closing { record.detected = record.detected.min(cutoff); }
            output.submit_health(record)?;
        }
        let admitted = output.published_or(receipt.boundary.time);
        for evidence in std::mem::take(&mut self.outcomes.sensitive) {
            output.record_loss(evidence, admitted)?;
        }
        // `ordinary` holds ordinary-scope losses only.
        let mut due: Vec<_> = self.outcomes.ordinary.extract_if(.., |evidence| matches!(evidence.scope,
            LossScope::Ordinary(range) if closing.is_some() || ready.is_some_and(|ready| range.last_t_us <= ready)))
            .filter_map(|evidence| match evidence.scope {
                LossScope::Ordinary(range) => Some((range, evidence)),
                LossScope::Sensitive => None,
            })
            .collect();
        due.sort_by_key(|(range, _)| (range.first_t_us, range.last_t_us));
        for (mut range, mut evidence) in due {
            if let Some(cutoff) = closing {
                if range.first_t_us > cutoff { continue; }
                if range.last_t_us > cutoff {
                    range.last_t_us = cutoff;
                    evidence.count = LossCount::Unknown;
                    evidence.scope = LossScope::Ordinary(range);
                }
            }
            output.admit_loss(evidence, range.last_t_us)?;
        }
        Ok(())
    }

    // Release only the private reservations owned by the discarded slot.
    // Leaving them pending would pin the input progress at its receipt.
    fn make_room(&mut self, requests: &mut ProvisionalRequests) {
        if self.slots.len() == MAX_SLOTS && let Some(Slot::Input(input)) = self.slots.pop_front() {
            requests.retire_input(input.input);
        }
    }

    pub fn push(&mut self, input: ClassifiedControlInput, requests: &mut ProvisionalRequests) {
        self.make_room(requests);
        self.slots.push_back(Slot::Input(input));
    }

    pub fn boundary(&mut self, at: SessionTimeUs, kind: HeldBoundary, selection: Selection, requests: &mut ProvisionalRequests) {
        self.make_room(requests);
        self.slots.push_back(Slot::Boundary { at, kind, selection });
    }

    /// Keep only the certified prefix before `before`. Rows outside it that
    /// start before the closing boundary `close_at` were admitted and are
    /// counted as lost; rows at or after `close_at` were never admitted.
    pub fn retain_prefix(
        &mut self, before: SessionTimeUs, close_at: SessionTimeUs, hook_before: Option<QpcTick>,
        requests: &mut ProvisionalRequests,
    ) {
        let reason = if hook_before.is_some() { LossReason::HookLost } else { LossReason::ProducerStall };
        for _ in 0..self.slots.len() {
            let Some(slot) = self.slots.pop_front() else { break; };
            match slot {
                Slot::Input(input) => {
                    let correlated = &input.input.normalized.correlated;
                    let promotion_covered = hook_before.is_none_or(|before| correlated.promotion.as_ref()
                        .is_none_or(|promotion| promotion.pen.receipt.qpc < before && promotion.pointer.receipt.qpc < before));
                    if promotion_covered && Self::covered(correlated, before) {
                        self.slots.push_back(Slot::Input(input));
                    } else {
                        if correlated.first.time.recv_t_us < close_at {
                            self.note_records_lost(reason, [&correlated.first], None);
                        }
                        requests.retire_input(input.input);
                    }
                }
                Slot::Synchronization { at, edges, .. } if at >= before => {
                    if at < close_at {
                        self.note_edges_lost(reason, edges.len(), at);
                    }
                }
                Slot::Boundary { at, .. } if at >= before => {}
                slot => self.slots.push_back(slot),
            }
        }
        self.confirmed_text.retain(|(at, _)| *at < before);
    }

    pub fn synchronize(
        &mut self, at: SessionTimeUs, visit: Visit, held_modifiers: u8, released_modifiers: u8,
        edges: Vec<SyntheticHeldEdge>, requests: &mut ProvisionalRequests,
    ) {
        self.make_room(requests);
        self.slots.push_back(Slot::Synchronization { at, visit, held_modifiers, released_modifiers, edges });
    }

    pub fn note_input_device(&mut self, descriptor: &DeviceDescriptor) {
        self.touchpads.note(descriptor);
    }

    pub fn forget_input_device(&mut self, device: DeviceId) {
        self.touchpads.forget(device);
        self.hid.reset(Some(device));
    }

    /// An optional HID loss resets only touchpad and multi-axis publication state.
    pub fn reset_optional_hid(&mut self) {
        self.hid.reset_optional();
    }

    pub fn note_device_inventory_loss(&mut self) {
        self.touchpads.mark_uncertain();
    }

    pub fn reset_device_inventory(&mut self) {
        self.touchpads.reset();
        self.hid.reset(None);
    }

    /// Whether a pen report, and one with pressure, was published.
    pub fn pen_observation(&self) -> (bool, bool) {
        (self.pen.observed, self.pen.pressure)
    }

    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    // A matched row may straddle the exclusive context boundary.
    // Keep the entire row private until every constituent is covered.
    fn covered(row: &CorrelatedInput, before: SessionTimeUs) -> bool {
        row.records().all(|record| record.time.recv_t_us < before)
    }

    fn first_slot(&self) -> Option<SessionTimeUs> {
        self.slots.front().map(|slot| match slot {
            Slot::Input(input) => input.input.receipt(),
            Slot::Boundary { at, .. } | Slot::Synchronization { at, .. } => *at,
        })
    }

    /// The certified prefix that no unresolved slot holds back, up to `through`.
    fn ready(&self, certified_before: Option<SessionTimeUs>, through: SessionTimeUs) -> Option<SessionTimeUs> {
        certified_before.map(|certified| self.unresolved_before().map_or(certified, |pending| pending.min(certified)).min(through))
    }

    pub fn unresolved_before(&self) -> Option<SessionTimeUs> {
        [self.first_slot(), self.confirmed_text.front().map(|(at, _)| *at)].into_iter().flatten().min()
    }

    pub fn stage_confirmed(&mut self, text: ConfirmedText, receipt: Receipt) {
        if text.callback_at < receipt.boundary.qpc { return; }
        let Ok(at) = receipt.clock.time(text.observed_at) else { return };
        if self.confirmed_text.len() == MAX_CONFIRMED_TEXT { self.confirmed_text.pop_front(); }
        self.confirmed_text.push_back((at, text));
    }

    /// Return a consumed staging gap unless a later held snapshot already followed it.
    pub fn drain(
        &mut self, context: &mut Context<'_>, output: &mut InputWriter,
        requests: &mut ProvisionalRequests, blinds: &mut Blinds, receipt: Receipt, through: SessionTimeUs,
        certified_before: Option<SessionTimeUs>, final_boundary: bool,
    ) -> Result<Option<SessionTimeUs>, ProbeError> {
        let mut resync_after = None;
        let elevated = context.visit().is_some_and(Visit::is_elevated);
        let observed = if elevated {
            receipt.clock.time(receipt.qpc)?.max(through)
        } else {
            through
        };
        loop {
            let ready = self.ready(certified_before, through);
            self.admit_outcomes(ready, None, receipt, output, blinds)?;
            match self.drain_confirmed_text(context, output, receipt, through, observed, certified_before, final_boundary)? {
                Some(ControlFlow::Continue(())) => continue,
                Some(ControlFlow::Break(())) => break,
                None => {}
            }
            let Some(at) = self.first_slot().filter(|at| *at <= through) else { break };
            if elevated && !final_boundary && let Some(Slot::Input(row)) = self.slots.front()
                && !Self::covered(&row.input.normalized.correlated, through)
            { break; }
            self.flush_motion(at, false, receipt, output)?;
            let Front::Publish { approval, ime, into_redaction, cause } = self.decide_front(context, receipt, observed, at, final_boundary)
            else { break };
            match self.slots.pop_front().expect("gate has a front slot") {
                Slot::Boundary { at, kind, selection } => {
                    if is_closing(kind) {
                        self.suppression_log.end(at);
                        self.suppression_log.flush();
                        self.finish_redaction(Some(at));
                        self.flush_redactions(at, receipt, output)?;
                    }
                    self.close(at, kind, selection, receipt, output)?;
                }
                Slot::Synchronization { at, visit, held_modifiers, released_modifiers, edges } => {
                    self.publish_synchronization(at, visit, held_modifiers, released_modifiers, edges, context, output, receipt)?;
                    resync_after = None;
                }
                Slot::Input(classified) => match approval {
                    Ok((proof, focus)) => {
                        self.suppression_log.end(at);
                        self.publish(classified.input, proof, focus, ime, context, output, requests, receipt)?;
                    }
                    Err(class) => {
                        self.suppression_log.suppress(class, cause, at);
                        self.suppress_input(classified.input, class, into_redaction, at, |t| context.count_suppressed(t), requests);
                    }
                }
            }
        }
        // An IME run whose commit window passed without a commit, or any
        // run at a closing boundary, is unknown text (INP-3).
        let confirmed_text = &self.confirmed_text;
        let pending = |generation, first| confirmed_text.iter().any(|(at, text)| text.visit.generation == generation
            && receipt.clock.time(text.callback_at).unwrap_or(*at) >= first);
        while let Some(run) = self.ime_runs.due(observed, final_boundary, MAX_WAIT_US, pending) {
            publish_ime_unknown(output, run, receipt)?;
        }
        if final_boundary || self.active_key_visit.is_some_and(|key| key.generation.is_some() && !context.is_current(key.proof, key.generation)) {
            let completion = if final_boundary { Some(through) } else {
                certified_before.map(|bound| bound.min(through)).filter(|at| self.slots.is_empty()
                    && context.focus_boundary().and_then(|qpc| receipt.clock.time(qpc).ok())
                        .is_some_and(|boundary| boundary < *at))
            };
            if let Some(through) = completion {
                let end = self.active_key_visit.and_then(|visit| visit.generation)
                    .and_then(|generation| context.focus_end(generation, receipt.clock));
                if final_boundary || end.is_some_and(|at| at <= through) {
                    self.finish_redaction(end.or(final_boundary.then_some(through)));
                    let publish_at = end.map_or(through, |at| at.max(output.published_or(receipt.boundary.time)));
                    self.flush_redactions(publish_at, receipt, output)?;
                    let selection = if final_boundary { Selection::All } else { Selection::KeyVisit };
                    self.close(publish_at, HeldBoundary::FocusChanged, selection, receipt, output)?;
                }
            }
        }
        if let Some(bound) = certified_before.or(final_boundary.then_some(through)) {
            let available = self.unresolved_before().map_or(bound, |pending| bound.min(pending)).min(through);
            self.flush_motion(available, final_boundary, receipt, output)?;
        }
        let ready = self.ready(certified_before, through);
        self.admit_outcomes(ready, final_boundary.then_some(through), receipt, output, blinds)?;
        // C5 (D-3 A): one row per ended suppression interval, with counts only.
        for interval in context.take_suppressions(ready, final_boundary.then_some(through)) {
            let Some(end) = interval.end else { continue };
            let at = output.raised(end);
            let row = json!({ "kind": "suppressed_interval", "reason": interval.reason,
                "start_t_us": interval.start, "end_t_us": end, "input_suppressed": interval.input,
                "admission_epoch": receipt.boundary.epoch });
            output.submit(at, row)?;
        }
        context.note_held_buttons(self.held.buttons_down());
        if let Some(published) = output.published() {
            context.prune_visits(published, receipt.clock, self.active_key_visit.and_then(|visit| visit.generation));
        }
        Ok(resync_after)
    }

    fn wait_commit(elapsed: i64, before: Option<SessionTimeUs>, at: SessionTimeUs, closing: bool) -> bool {
        !closing && elapsed < MAX_WAIT_US && before.is_none_or(|prefix| prefix <= at)
    }

    fn wait_focus(focus: ReceiptFocus, elapsed: i64) -> bool {
        matches!(focus, ReceiptFocus::Pending(_)) && elapsed < MAX_WAIT_US
    }

    /// Decide the front confirmed text commit when it precedes every slot:
    /// none without one, `Break` while it waits for focus confirmation, and
    /// `Continue` once it was published or lost.
    fn drain_confirmed_text(
        &mut self, context: &mut Context<'_>, output: &mut InputWriter, receipt: Receipt, through: SessionTimeUs,
        observed: SessionTimeUs, certified_before: Option<SessionTimeUs>, final_boundary: bool,
    ) -> Result<Option<ControlFlow<()>>, ProbeError> {
        let Some(&(at, ref text)) = self.confirmed_text.front() else { return Ok(None) };
        if self.first_slot().is_some_and(|first| at >= first) {
            return Ok(None);
        }
        if text.source_read.is_some() && let Some(last) = output.published().filter(|last| *last > at) {
            let (at, text) = self.confirmed_text.pop_front().expect("confirmed text was present");
            self.ime_runs.commit(text.visit.generation, receipt.clock.time(text.callback_at).unwrap_or(at), MAX_WAIT_US);
            output.record_loss(text_loss(LossReason::LateCommit, at), last)?;
            return Ok(Some(ControlFlow::Continue(())));
        }
        let elapsed = observed.0.saturating_sub(at.0);
        if Self::wait_commit(elapsed, certified_before, at, final_boundary) {
            return Ok(Some(ControlFlow::Break(())));
        }
        let (at, text) = self.confirmed_text.pop_front().expect("confirmed text was present");
        self.flush_motion(at, false, receipt, output)?;
        // A published or lost commit resolves its IME run (INP-3, I7).
        self.ime_runs.commit(text.visit.generation, receipt.clock.time(text.callback_at).unwrap_or(at), MAX_WAIT_US);
        let callback_fresh = text.source_read.is_none() || receipt.clock.time(text.callback_at)
            .is_ok_and(|callback| observed.0.saturating_sub(callback.0) <= MAX_WAIT_US);
        if at <= through && elapsed <= MAX_WAIT_US && callback_fresh
            && certified_before.is_some_and(|prefix| prefix > at) && context.confirm_text(&text)
        {
            let source = receipt.clock.time(text.callback_at).ok();
            let generation = Some(text.visit.generation);
            let commit = TextCommit {
                text: Some(text.text), provenance: TextOrigin::TextEditCompositionFinalized,
                status: if text.valid { TextStatus::Confirmed } else { TextStatus::Invalid },
            };
            self.flush_redactions(at, receipt, output)?;
            publish_text(output, at, receipt, generation, source, commit)?;
        } else {
            // A commit that cannot be confirmed in time is a typed loss (I7).
            self.note_loss(text_loss(LossReason::LateCommit, at));
        }
        Ok(Some(ControlFlow::Continue(())))
    }

    /// Whether the front slot, first received at `at`, is decided now. Only
    /// an input slot reads the approval; other slots never consult it.
    fn decide_front(
        &self, context: &mut Context<'_>, receipt: Receipt, observed: SessionTimeUs, at: SessionTimeUs, final_boundary: bool,
    ) -> Front {
        let mut ime = ImeState::Unknown;
        // A hook-only key with an uncertain focus joins an adjacent open redacted visit.
        let mut into_redaction = false;
        let Some(Slot::Input(classified)) = self.slots.front() else {
            return Front::Publish { approval: Err(SuppressionClass::ApprovalUnknown), ime, into_redaction, cause: None };
        };
        let correlated = &classified.input.normalized.correlated;
        // The development log's cause of a hook-only `ApprovalUnknown`.
        let mut cause = None;
        let mut approval = match classified.disposition {
            ControlDisposition::Recorder => Err(SuppressionClass::RecorderControl),
            ControlDisposition::Uncertain => Err(SuppressionClass::ControlUncertain),
            ControlDisposition::Application if hook_only(correlated) => {
                // Stage I3: approval from the visit timeline (§6.4).
                let qpc = correlated.first.packet.receipt.qpc;
                let key = matches!(correlated.first.action, Action::Key(_));
                match context.hook_receipt(qpc, receipt.clock) {
                    HookReceipt::Pending if !final_boundary && observed.0.saturating_sub(at.0) < MAX_WAIT_US => return Front::Wait,
                    HookReceipt::Covered(visit) => {
                        cause = Some(UnknownCause::HookApprovalFailed);
                        hook_approval(visit, qpc, context)
                    }
                    HookReceipt::FocusUncertain { before, after } if key => {
                        into_redaction = self.redactions.is_open() && self.active_key_visit
                            .and_then(|visit| visit.generation).is_some_and(|open| open == before || open == after.generation);
                        Err(SuppressionClass::FocusUncertain)
                    }
                    // A pointer record needs only a stable approved foreground.
                    HookReceipt::FocusUncertain { after, .. } => {
                        cause = Some(UnknownCause::HookApprovalFailed);
                        hook_approval(after, qpc, context).map(|(proof, _)| (proof, ReceiptFocus::Unknown))
                    }
                    HookReceipt::Pending => {
                        cause = Some(UnknownCause::HookPending);
                        Err(SuppressionClass::ApprovalUnknown)
                    }
                    HookReceipt::Unknown => {
                        cause = Some(UnknownCause::HookUnknown);
                        Err(SuppressionClass::ApprovalUnknown)
                    }
                }
            }
            ControlDisposition::Application => approved_receipt(&classified.input, context),
        };
        if let Ok((proof, focus)) = approval && let Action::Key(key) = correlated.first.action {
            let at = correlated.first.time.recv_t_us;
            let elapsed = observed.0.saturating_sub(at.0);
            if Self::wait_focus(focus, elapsed) {
                if !final_boundary {
                    return Front::Wait;
                }
                approval = Ok((proof, focus.visit().map_or(ReceiptFocus::Unknown, ReceiptFocus::Historical)));
            }
            let deadline = SessionTimeUs(at.0.saturating_add(MAX_WAIT_US));
            if key.down && key.virtual_key != VK_PACKET && focus.target(receipt.clock, deadline) == TextTarget::Editable
                && let Some(visit) = focus.visit()
            {
                if !final_boundary && elapsed < MAX_WAIT_US {
                    let Some(state) = context.ime_for_key(visit, correlated.first.id,
                        correlated.first.packet.receipt.qpc, std::time::Duration::from_micros(MAX_WAIT_US as u64),
                        std::time::Duration::from_micros((MAX_WAIT_US - elapsed) as u64))
                    else { return Front::Wait };
                    ime = state;
                }
            }
        }
        let cause = match approval {
            Err(SuppressionClass::ApprovalUnknown) if crate::devlog::ENABLED => cause.or_else(|| Some(raw_unknown_cause(&classified.input))),
            _ => None,
        };
        Front::Publish { approval, ime, into_redaction, cause }
    }

    /// A held-state synchronization slot: its synthetic edges are published
    /// when its visit is confirmed, keys only on a safe text target.
    fn publish_synchronization(
        &mut self, at: SessionTimeUs, visit: Visit, held_modifiers: u8, released_modifiers: u8,
        edges: Vec<SyntheticHeldEdge>, context: &mut Context<'_>, output: &mut InputWriter, receipt: Receipt,
    ) -> Result<(), ProbeError> {
        let mut witnessed = self.modifier_knowledge.awaiting_confirmation;
        self.modifier_knowledge = ModifierKnowledge::from_released(0);
        if !context.confirm_focus(visit) {
            self.suppress_at(SuppressionClass::UnconfirmedSynchronization, edges.len() as u64, at);
            return Ok(());
        }
        let deadline = SessionTimeUs(at.0.saturating_add(MAX_WAIT_US));
        let safe_target = context.approve_receipt(visit.receipt_proof(), visit.started_at, visit.started_at)
            .is_some_and(|focus| matches!(focus.target(receipt.clock, deadline),
                TextTarget::Editable | TextTarget::NonText | TextTarget::TypingUnknown));
        if safe_target {
            self.modifier_knowledge = ModifierKnowledge::from_released(released_modifiers);
        }
        self.finish_suppression(at, receipt, output)?;
        let mut rows = Vec::with_capacity(edges.len() + 1);
        rows.push(json!({ "kind": "held_state_sync", "synthetic": true,
            "focus_generation": visit.generation, "admission_epoch": receipt.boundary.epoch }));
        for edge in edges {
            if !safe_target
                && matches!(edge.edge.identity.holding, Holding::Key { .. })
            {
                self.suppress_at(SuppressionClass::UnconfirmedSynchronization, 1, at);
                continue;
            }
            if edge.edge.down && let Some(modifier) = modifier_of(edge.edge.identity) {
                witnessed |= modifier_bit(modifier);
            }
            rows.push(held_row(edge, receipt));
            self.held.published(edge.edge);
        }
        if safe_target {
            self.modifier_knowledge.known |= witnessed & held_modifiers & self.held.modifiers_and_buttons().0;
        }
        output.submit_boundary(at, rows)
    }

    // Pending presses no longer participate in draft decisions. Close them
    // only once the returning row is public, before its pointer masks or links.
    fn finish_suppression(&mut self, at: SessionTimeUs, receipt: Receipt, output: &mut InputWriter) -> Result<(), ProbeError> {
        let edges = self.held.finish_suppression();
        if edges.is_empty() { return Ok(()); }
        devlog!("gate", "held_suppression_end count={}", edges.len());
        output.submit_boundary(at, edges.into_iter().map(|edge| held_row(edge, receipt)).collect())
    }

    /// An input slot suppressed by `class`; a key joins the open redacted
    /// visit when `into_redaction`.
    fn suppress_input(
        &mut self, input: HeldInput, class: SuppressionClass, into_redaction: bool, at: SessionTimeUs,
        count_suppressed: impl FnOnce(SessionTimeUs), requests: &mut ProvisionalRequests,
    ) {
        if class == SuppressionClass::NotApproved && !into_redaction {
            self.held.defer_release(&input);
        }
        if !(into_redaction && self.redactions.join_open()) {
            self.suppress_at(class, 1, at);
        }
        if matches!(class, SuppressionClass::NotApproved | SuppressionClass::ApprovalUnknown) {
            count_suppressed(at);
        }
        if matches!(input.first().action, Action::Key(_)) {
            // Without an approved classification, even the affected side is private.
            self.modifier_knowledge.conceal(u8::MAX);
        }
        if let InputSample::Hid(sample) = &input.first().packet.sample {
            self.hid.reset(Some(sample.device));
        }
        requests.retire_suppressed(input);
    }

    fn publish(
        &mut self, mut input: HeldInput, proof: ForegroundAtReceipt, focus: ReceiptFocus, ime: ImeState, context: &mut Context<'_>,
        output: &mut InputWriter, requests: &mut ProvisionalRequests, receipt: Receipt,
    ) -> Result<(), ProbeError> {
        let at = input.first().time.recv_t_us;
        let visit = VisitKey { proof, generation: focus.generation() };
        let report_scope = focus.visit().and_then(Visit::elevated_binding);
        let touchpad = self.touchpads.sole().filter(|_| clean_null_pointer(&input.normalized)).and_then(|device| {
            let contact = self.hid.overlapping_contact(device, at, proof)?;
            Some((device, json!({
                "report_reference": contact.reference,
                "receipt_gap_us": at.0.checked_sub(contact.at.0)?,
            })))
        });
        if let Some((device, _)) = &touchpad && let Some(details) = &mut input.normalized.pointer {
            details.points.origin = InputOrigin::Touchpad;
            details.points.device = Evidence::Observed(*device);
        }
        let first = input.first();
        let report_reference = matches!(&first.packet.sample, InputSample::Hid(_))
            .then(|| self.hid_reference(&first.packet, report_scope)).flatten();
        let approved_promotion = input.normalized.correlated.promotion.as_ref().filter(|link| {
            link.pen.foreground_at_receipt == Some(proof) && promotion_focus(link, proof, context)
        });
        let draft = match first.action {
            Action::Key(key) => self.key_row(&input, key, proof, focus, visit, ime, context, output, receipt)?,
            Action::Button { logical, down, .. } =>
                Some(self.button_row(&input, logical, down, proof, focus, approved_promotion.is_some(), context, receipt)?),
            Action::Motion(_) => self.motion_row(&input, proof, visit, requests),
            Action::Wheel { axis, value } => {
                let pointer = input.normalized.pointer;
                Some(RowDraft::new(json!({
                    "kind": "scroll", "axis": axis, "wheel": value,
                    "raw_wheel": pointer.as_ref().map(|pointer| pointer.raw_wheel),
                    "hook_wheel": pointer.as_ref().map(|pointer| pointer.hook_wheel),
                }), first))
            }
            Action::Hid => self.hid_row(&input, report_reference.as_deref(), proof),
            Action::AltGrCompanion => {
                // A key of a possibly sensitive visit: counted in the stream totals only.
                self.note_suppressed(SuppressionClass::NotPublishable, 1);
                None
            }
        };
        let Some(mut draft) = draft else {
            requests.retire_input(input);
            return Ok(());
        };
        self.flush_redactions(at, receipt, output)?;
        self.finish_suppression(at, receipt, output)?;
        let mut row = std::mem::take(&mut draft.row);
        let event_time = self.decorate(&mut row, &input, draft.source_time, draft.publish_edge, proof, touchpad, approved_promotion, report_scope, receipt)?;
        let pointer = input.normalized.pointer;
        let geometry = pointer.map_or(first.geometry, |pointer| pointer.points.geometry);
        let kind = match first.action {
            Action::Motion(_) => Some(ProvisionalInputKind::PreMotion),
            Action::Button { down, .. } => Some(if down { ProvisionalInputKind::PreAction } else { ProvisionalInputKind::Next }),
            Action::Key(key) => Some(if key.down { ProvisionalInputKind::PreAction } else { ProvisionalInputKind::Next }),
            Action::Wheel { axis, .. } => Some(ProvisionalInputKind::Scroll { axis }),
            Action::Hid => first.pen_transition.map(|down| if down { ProvisionalInputKind::PreAction } else { ProvisionalInputKind::Next }),
            Action::AltGrCompanion => None,
        };
        let permit_observation = draft.permit_observation;
        let links = if let Some(kind) = kind.filter(|_| permit_observation) {
            let observation = requests.choose(&input, geometry, proof, kind);
            let device = pointer.map_or(input.normalized.origin.device, |pointer| pointer.points.device).observed();
            requests.retire_except(&input, observation);
            let monitor = pointer.map_or(first.monitor, |pointer| pointer.points.monitor).observed();
            let raw_click = matched_hardware_down(&input, proof);
            requests.complete_action(observation, geometry, monitor, proof, device, event_time, kind, first.admission, raw_click)
        } else {
            requests.retire_except(&input, None);
            None
        };
        #[cfg(feature = "dev-log")]
        let linked = links.is_some();
        #[cfg(feature = "dev-log")]
        let diagnostic = match first.action {
            Action::Button { down, .. } if !linked || (down && matches!(focus, ReceiptFocus::Unknown | ReceiptFocus::Historical(_))) =>
                Some((down, button_decision(&row, permit_observation, linked))),
            _ => None,
        };
        output.submit_linked(at, row, links)?;
        #[cfg(feature = "dev-log")]
        if let Some((down, decision)) = diagnostic {
            // The published holding still describes the state before after_submit.
            let prior = input.edge.is_some_and(|edge| self.held.contains(edge));
            let visit_state = match focus {
                ReceiptFocus::Unknown => "unknown",
                ReceiptFocus::Historical(_) => "historical",
                _ => "current",
            };
            devlog!("gate", "{} recv_us={} raw_proof={} visit={} edge={} held_before={} permit_observation={} linked={} physical_prior={:?} physical_repeat={:?} correlation={:?} publish_edge={} decision={}",
                if down { "pointer_down_submitted" } else { "pointer_up_submitted" },
                at.0, input.normalized.correlated.slots().any(receipt_proven), visit_state,
                input.edge.is_some(), prior, permit_observation, linked, input.button_prior,
                input.repeat, input.normalized.correlated.correlation, draft.publish_edge, decision);
        }
        self.after_submit(draft, &input, visit, proof, report_reference, context, output, requests, receipt)?;
        Ok(())
    }

    /// The row of a key, or none when its visit is redacted. A change of key
    /// visit first closes the held state of the previous one.
    fn key_row(
        &mut self, input: &HeldInput, key: Key, proof: ForegroundAtReceipt, focus: ReceiptFocus, visit: VisitKey,
        ime: ImeState, context: &mut Context<'_>, output: &mut InputWriter, receipt: Receipt,
    ) -> Result<Option<RowDraft>, ProbeError> {
        let at = input.receipt();
        let deadline = SessionTimeUs(at.0.saturating_add(MAX_WAIT_US));
        let target = focus.target(receipt.clock, deadline);
        let target = if matches!(target, TextTarget::Editable | TextTarget::NonText | TextTarget::TypingUnknown)
            && !focus.visit().is_some_and(|visit| context.confirm_focus(visit))
        {
            TextTarget::PossiblySensitive
        } else {
            target
        };
        if let Some(old) = self.active_key_visit.filter(|old| *old != visit) {
            self.ime_runs.end(at);
            let end = old.generation.and_then(|generation| context.focus_end(generation, receipt.clock));
            self.finish_redaction(end);
            let public_at = end.filter(|end| *end <= at).unwrap_or(receipt.boundary.time)
                .max(output.published_or(receipt.boundary.time));
            self.close(public_at, HeldBoundary::FocusChanged, Selection::KeyVisit, receipt, output)?;
        }
        self.active_key_visit = Some(visit);
        if matches!(target, TextTarget::Password | TextTarget::PossiblySensitive) {
            self.ime_runs.end(at);
            self.modifier_knowledge.conceal(u8::MAX);
            self.keyboard_text.reset();
            if key.down {
                let start = focus.visit().and_then(|visit| receipt.clock.time(visit.started_at).ok());
                self.redactions.count_key(start);
            }
            return Ok(None);
        }
        self.key_draft(input, key, proof, visit, target, ime, |run| publish_ime_unknown(output, run, receipt))
    }

    // Only keys that have passed the focus and privacy checks reach this point.
    fn key_draft(&mut self, input: &HeldInput, key: Key, proof: ForegroundAtReceipt, visit: VisitKey,
        target: TextTarget, ime: ImeState, emit_unknown: impl FnOnce(ImeRun) -> Result<(), ProbeError>,
    ) -> Result<Option<RowDraft>, ProbeError> {
        let normal = &input.normalized;
        let first = &normal.correlated.first;
        let at = first.time.recv_t_us;
        let published_press = input.edge.is_some_and(|edge| self.held.contains(edge));
        // Stage I4: a down is a press only when the key was privately
        // known up since the last boundary. Any other first down after
        // a boundary is not a press, a pre-action trigger or text input.
        let press = key.down && !published_press && matches!(input.repeat, Evidence::Observed(false));
        let unknown_press = key.down && !published_press && !press;
        let held_across = unknown_press && matches!(input.repeat, Evidence::Observed(true) | Evidence::Uncertain { .. });
        self.finish_redaction(None);
        let mut commits = Vec::new();
        // D-4c: a mixed field publishes keys with unknown typing and infers no text.
        let typing = if target == TextTarget::TypingUnknown || target == TextTarget::Editable && unknown_press {
            Typing::Unknown
        } else if target == TextTarget::Editable {
            if let Some(layout) = proof.focus.map(|focus| focus.keyboard_layout) {
                let text = self.keyboard_text.key(input, key, layout, ime);
                commits = text.commits;
                text.typing
            } else {
                Typing::Unknown
            }
        } else {
            Typing::NonText
        };
        // A composing text key opens or extends the field's IME run; any
        // other key down but a modifier ends it (INP-3).
        if key.down && matches!(typing, Typing::ImeComposing) {
            if text_key(key.virtual_key) && let Some(run) = self.ime_runs.compose(visit.generation, at, MAX_WAIT_US) {
                emit_unknown(run)?;
            }
        } else if key.down && (key.modifier.is_none() || target == TextTarget::Editable && ime != ImeState::Composing) {
            // A modifier ends it only when its IME state read shows a change.
            self.ime_runs.end(at);
        }
        // A text key whose text could not be inferred is written as unknown text (INP-3).
        let text_target = matches!(target, TextTarget::Editable | TextTarget::TypingUnknown);
        if text_target && key.down && matches!(typing, Typing::Unknown) && text_key(key.virtual_key) {
            commits.push(TextCommit::unknown());
        }
        let permit_observation = if text_target && key.down {
            let first_in_burst = self.last_text_key.replace((visit, at)).is_none_or(|(old, last)| {
                old != visit || at.0.saturating_sub(last.0) >= TEXT_BURST_US
            });
            press && first_in_burst
        } else {
            if key.down { target == TextTarget::NonText && press } else { published_press }
        };
        let (raw_input, keyboard_hook) = normal.correlated.keyboard_witnesses();
        let mut raw_input = json!(raw_input);
        let mut keyboard_hook = json!(keyboard_hook);
        if key.virtual_key == VK_PACKET {
            // VK_PACKET carries a UTF-16 unit in the scan field. Text
            // evidence belongs to the editable-only text_commit path.
            if raw_input.is_object() {
                raw_input["make_code"] = Value::Null;
            }
            if keyboard_hook.is_object() {
                keyboard_hook["scan_code"] = Value::Null;
            }
        }
        let knowledge = self.modifier_knowledge.after(input, key);
        let row = json!({
            "kind": if key.down { "key_down" } else { "key_up" },
            "vk": key.virtual_key, "scan": key.scan.map(ScanCode::folded),
            "scan_prefix": key.scan.map(|scan| scan.prefix), "key": normal.key_name,
            "raw_input": raw_input, "keyboard_hook": keyboard_hook,
            "mods": modifiers_in(input.held.modifiers & knowledge.known), "mods_known": modifiers_in(knowledge.known),
            "repeat": key.down.then_some(published_press).filter(|repeat| *repeat || press),
            "held_across_boundary": held_across.then_some(true),
            "press_unavailable": (!key.down && !published_press).then_some(true), "typing": typing,
            "ime": (target == TextTarget::Editable && key.down && key.virtual_key != VK_PACKET).then_some(ime),
            "layout": proof.focus.map(|focus| focus.keyboard_layout), "focus_generation": visit.generation,
        });
        Ok(Some(RowDraft {
            permit_observation, publish_edge: !unknown_press, modifier_knowledge: Some(knowledge), commits,
            ..RowDraft::new(row, first)
        }))
    }

    /// The row of a pointer button, with the element under a current down.
    fn button_row(
        &self, input: &HeldInput, logical: Button, down: bool, proof: ForegroundAtReceipt, focus: ReceiptFocus,
        promoted_link: bool, context: &mut Context<'_>, receipt: Receipt,
    ) -> Result<RowDraft, ProbeError> {
        let normal = &input.normalized;
        let first = &normal.correlated.first;
        let pointer = normal.pointer;
        let mut element = None;
        let points = pointer.as_ref().map(|pointer| pointer.points);
        if down && context.is_current(proof, focus.generation()) && let Some(points) = points
            && let (Evidence::Observed(point), Evidence::Observed(geometry)) = (points.event_position, points.geometry)
        {
            element = context.pointer_query(point, geometry, receipt.clock, receipt.qpc, Some(first.packet.receipt.qpc))?;
        }
        Ok(self.button_draft(input, logical, down, promoted_link, element))
    }

    fn button_draft(&self, input: &HeldInput, logical: Button, down: bool, promoted_link: bool,
        element: Option<super::super::context::PointerLink>) -> RowDraft {
        let normal = &input.normalized;
        let first = &normal.correlated.first;
        let pointer = normal.pointer;
        let promoted = normal.origin.origin == InputOrigin::PenPromoted;
        let published = input.edge.is_some_and(|edge| self.held.contains(edge));
        let repeat = down && !promoted && matches!(input.repeat, Evidence::Observed(true));
        let mut row = json!({ "kind": if down { "pointer_down" } else { "pointer_up" }, "button": logical,
            "button_physical": pointer.as_ref().map(|p| p.physical_button),
            "pen_promotion": promoted.then_some(true),
            "press_unavailable": (!down && !published).then_some(true),
            "physical_press": promoted_link.then_some(false),
            "element": element });
        if repeat {
            // Gate 3 must not open another pair, including after a private down.
            row["repeat"] = if published { Value::Bool(true) } else { Value::Null };
        }
        RowDraft {
            publish_edge: !repeat,
            permit_observation: !repeat && !promoted_link && input.edge.is_some() && down != published,
            ..RowDraft::new(row, first)
        }
    }

    /// The row of a cursor motion, or none when the motion is only counted
    /// in its second's `input_health` row.
    fn motion_row(
        &mut self, input: &HeldInput, proof: ForegroundAtReceipt, visit: VisitKey, requests: &mut ProvisionalRequests,
    ) -> Option<RowDraft> {
        let normal = &input.normalized;
        let first = &normal.correlated.first;
        let at = first.time.recv_t_us;
        let pointer = normal.pointer;
        let counts = MotionCounts::at(&mut self.motion, at);
        // Raw packets without a cursor sample are device-delta evidence only (stage I2).
        if !normal.cursor_motion {
            counts.raw_motion(first);
            return None;
        }
        counts.coalesced = counts.coalesced.saturating_add(u64::from(
            pointer.map_or(0, |pointer| pointer.raw_packets.saturating_sub(1))));
        counts.thinned = counts.thinned.saturating_add(u64::from(input.motion_thinned));
        requests.pointer_moved(at, first.admission, proof, visit.generation, pointer.map(|pointer| pointer.points));
        if input.motion_thinned {
            return None;
        }
        // Only the hook slot can carry a pre_motion request. Raw-only
        // samples during hook loss still belong in Input.
        let permit_observation = normal.correlated.slots().any(|slot| slot.observation.is_some());
        Some(RowDraft { permit_observation, ..RowDraft::new(json!({ "kind": "pointer_move" }), first) })
    }

    /// The row of a HID report, or none when it is not publishable or thinned.
    fn hid_row(&mut self, input: &HeldInput, report_reference: Option<&str>, proof: ForegroundAtReceipt) -> Option<RowDraft> {
        let first = input.first();
        let at = first.time.recv_t_us;
        let InputSample::Hid(sample) = &first.packet.sample else {
            self.suppress_at(SuppressionClass::NotPublishable, 1, at);
            return None;
        };
        let source_time = self.hid.scan_time(sample, at);
        if input.motion_thinned {
            let counts = MotionCounts::at(&mut self.motion, at);
            counts.thinned = counts.thinned.saturating_add(1);
            return None;
        }
        let (mut row, active) = self.hid.row(sample, at, report_reference, proof, source_time);
        let mut permit_observation = true;
        if sample.is_pen() {
            let published_tip = input.edge.is_some_and(|edge| self.held.contains(edge));
            row["contact_transition"] = json!(first.pen_transition.filter(|down| *down || published_tip));
            row["position_at_receipt"] = json!(first.packet.position_at_receipt);
            row["position_at_receipt_geometry"] = json!(first.geometry);
            permit_observation = match first.pen_transition { Some(down) => down != published_tip, None => false };
        }
        Some(RowDraft { permit_observation, source_time, active_pad_contact: active, ..RowDraft::new(row, first) })
    }

    /// The envelope and the origin, device, correlation and pointer fields
    /// every input row carries.
    fn decorate(
        &self, row: &mut Value, input: &HeldInput, source_time: Option<SessionTimeUs>, publish_edge: bool, proof: ForegroundAtReceipt,
        touchpad: Option<(DeviceId, Value)>, approved_promotion: Option<&PenPromotion>, report_scope: Option<VisitBinding>,
        receipt: Receipt,
    ) -> Result<RecordTime, ProbeError> {
        let normal = &input.normalized;
        let first = &normal.correlated.first;
        let at = first.time.recv_t_us;
        if let Some(link) = approved_promotion {
            row["pen_promotion_link"] = json!({
                "pen_report": self.hid_reference(&link.pen, report_scope),
                "pointer_report": self.hid_reference(&link.pointer, report_scope),
                "receipt_gap_us": link.gap_us,
            });
        }
        if matches!(first.action, Action::Key(_)) && normal.origin.origin == InputOrigin::Injected
            && let Some(candidates) = self.hid.ndof_key_candidates(at, proof)
        {
            row["ndof_button_candidates"] = candidates;
        }
        if normal.origin.origin == InputOrigin::Injected {
            let mut hints = self.injector_hints.clone();
            hints.extend(normal.origin.injector_hint.filter(|hint| !hints.contains(hint)));
            row["injector_hints"] = json!(hints);
        }
        row["window"] = json!(proof.window);
        if let Some((device, witness)) = touchpad {
            row["origin"] = json!(InputOrigin::Touchpad);
            row["device"] = json!(Evidence::Observed(device));
            // The held state and its synthetic edges keep the reporting device.
            row["source_device"] = json!(normal.origin.device);
            row["touchpad_contact_witness"] = witness;
        } else {
            row["origin"] = json!(normal.origin.origin);
            row["device"] = json!(normal.origin.device);
        }
        if matches!(normal.origin.origin, InputOrigin::PenPromoted | InputOrigin::TouchPromoted) {
            row["cursor_id"] = json!(normal.origin.cursor_id);
        }
        row["correlation"] = json!(normal.correlated.correlation);
        if let Some(cluster) = normal.correlated.cluster {
            row["cluster_raw"] = json!(cluster.raw);
            row["cluster_hooks"] = json!(cluster.hooks);
        }
        // A correlated group has at most one hook. Prefer its tick without
        // replacing the reporting provider's receipt that orders the group.
        let tick_witness = if matches!(first.packet.sample, InputSample::RawKey(_) | InputSample::RawPointer(_)) {
            normal.correlated.partners.iter().find(|slot| matches!(slot.packet.sample,
                InputSample::HookKey(_) | InputSample::HookPointer(_)) && slot.time.coarse.is_some()).unwrap_or(first)
        } else {
            first
        };
        let coarse = tick_witness.time.coarse;
        let late = coarse.filter(|_| !injected_hook(&tick_witness.packet.sample))
            .and_then(|tick| clock::message_tick_estimate(receipt.clock, tick_witness.tick_anchor, tick))
            .map(|estimate| estimate.is_late(at));
        let time = RecordTime { source_t_us: source_time, coarse, ..first.time };
        RowEnvelope::new(time, late, first.admission)
            .write(row).map_err(|_| unavailable("Encode the input row envelope"))?;
        if let Some(pointer) = normal.pointer {
            // `held` and `mods` are the published state after this row (INP-5).
            let (modifiers, buttons) = match input.edge.filter(|_| publish_edge) {
                Some(edge) => {
                    let mut after = self.held.clone();
                    after.published(edge);
                    after.modifiers_and_buttons()
                }
                None => self.held.modifiers_and_buttons(),
            };
            let points = pointer.points;
            row["pos"] = json!(points.event_position);
            row["pos_recv"] = json!(points.receipt_position);
            row["monitor"] = json!(points.monitor);
            row["held"] = json!(buttons_in(buttons));
            row["mods"] = json!(modifiers_in(modifiers));
            row["delta"] = json!(pointer.raw_relative);
            row["coalesced"] = json!(pointer.raw_packets.saturating_sub(1));
            row["warp"] = json!(pointer.warp);
            row["geometry"] = json!(points.geometry);
            row["pos_receipt_t_us"] = json!(points.event_position_receipt_t_us);
            row["pos_recv_receipt_t_us"] = json!(points.receipt_position_t_us);
            row["raw_absolute"] = json!(pointer.raw_absolute);
            row["raw_absolute_xy"] = json!(pointer.raw_absolute_packet.map(|(xy, _)| xy));
            row["raw_move_flags"] = json!(pointer.raw_absolute_packet.map(|(_, flags)| flags));
            row["raw_packets"] = json!(pointer.raw_packets);
        }
        Ok(time)
    }

    fn after_submit(
        &mut self, draft: RowDraft, input: &HeldInput, visit: VisitKey, proof: ForegroundAtReceipt,
        report_reference: Option<String>,
        context: &mut Context<'_>, output: &mut InputWriter, requests: &mut ProvisionalRequests, receipt: Receipt,
    ) -> Result<(), ProbeError> {
        let first = input.first();
        let at = first.time.recv_t_us;
        if let Some(knowledge) = draft.modifier_knowledge {
            self.modifier_knowledge = knowledge;
        }
        requests.activity(at);
        if draft.publish_edge && let Some(edge) = input.edge {
            self.held.published(edge);
        }
        if let Some(generation) = visit.generation {
            context.note_approved_input(generation, first.packet.receipt.qpc);
        }
        if let InputSample::Hid(sample) = &first.packet.sample {
            if sample.is_touchpad() {
                self.hid.observe_touchpad(sample.device, at, proof, report_reference.as_deref(), draft.active_pad_contact);
            }
            self.hid.observe_published_ndof(sample, at, report_reference, proof);
            self.pen.observe(sample);
        }
        for commit in draft.commits {
            publish_text(output, at, receipt, visit.generation, None, commit)?;
        }
        Ok(())
    }

    fn hid_reference(&self, input: &crate::protocol::ipc::CollectedInput, visit: Option<VisitBinding>) -> Option<String> {
        let key = self.reference_key.as_ref()?;
        let mut data = [0_u8; 9];
        data[0] = match input.sample.producer() {
            Producer::RawInput => 1,
            Producer::PointerHook => 2,
            // Touchpad and multi-axis reports have their own sequence space.
            Producer::OptionalHid => 3,
            _ => return None,
        };
        data[1..].copy_from_slice(&input.receipt.sequence.0.to_le_bytes());
        let mut hash = blake3::Hasher::new_keyed(key);
        if let Some(visit) = visit {
            hash.update(b"elevated report\0");
            hash.update(&visit.epoch.0.to_le_bytes());
            hash.update(&visit.source_generation.get().to_le_bytes());
            hash.update(&visit.grant.get().to_le_bytes());
            hash.update(&visit.focus_generation.0.to_le_bytes());
            hash.update(&visit.focus_revision.to_le_bytes());
            hash.update(&visit.resync_revision.get().to_le_bytes());
        }
        hash.update(&data);
        Some(hash.finalize().to_hex().as_str()[..32].to_owned())
    }

    fn finish_redaction(&mut self, end: Option<SessionTimeUs>) {
        if self.redactions.finish(end) {
            self.overflow = true;
        }
    }

    fn flush_redactions(&mut self, at: SessionTimeUs, receipt: Receipt, output: &mut InputWriter) -> Result<(), ProbeError> {
        for visit in self.redactions.completed.drain(..) {
            let row = json!({ "kind": "redacted", "field_start_t_us": visit.start, "field_end_t_us": visit.end,
                "key_count": visit.count, "admission_epoch": receipt.boundary.epoch });
            output.submit(at, row)?;
        }
        Ok(())
    }

    fn flush_motion(
        &mut self, through: SessionTimeUs, final_boundary: bool, receipt: Receipt, output: &mut InputWriter,
    ) -> Result<(), ProbeError> {
        let Some(counts) = &self.motion else { return Ok(()) };
        let end = SessionTimeUs(counts.second.saturating_add(1).saturating_mul(1_000_000));
        if !final_boundary && end > through {
            return Ok(());
        }
        let counts = self.motion.take().expect("motion bucket was present");
        if counts.coalesced == 0 && counts.thinned == 0 && counts.suppressed.is_empty() && counts.raw_motion.is_empty() {
            return Ok(());
        }
        let at = end.min(through).max(output.published_or(receipt.boundary.time));
        let row = json!({ "kind": "input_health", "session_second": counts.second,
            "raw_packets_coalesced": counts.coalesced, "motion_rows_thinned": counts.thinned,
            "suppressed": counts.suppressed,
            "raw_motion": counts.raw_motion.iter().map(|(device, (packets, x, y))| {
                json!({ "device": device, "packets": packets, "delta": [x, y] })
            }).collect::<Vec<_>>(),
            "admission_epoch": receipt.boundary.epoch });
        output.submit(at, row)?;
        Ok(())
    }

    fn close(
        &mut self, at: SessionTimeUs, kind: HeldBoundary, selection: Selection, receipt: Receipt, output: &mut InputWriter,
    ) -> Result<(), ProbeError> {
        let published = output.published_or(receipt.boundary.time);
        let at = if matches!(kind, HeldBoundary::InputGap | HeldBoundary::HookUnavailable
            | HeldBoundary::DeviceRemoved | HeldBoundary::RecorderControl | HeldBoundary::HidReportUnavailable) {
            published
        } else {
            at.max(published)
        };
        // Losses are typed `gap` rows; hook loss and device removal are blind
        // intervals written by the input owner. A boundary adds no marker row.
        // Every boundary ends the IME run; a closing one resolves it before its rows.
        self.ime_runs.end(at);
        while is_closing(kind) && let Some(run) = self.ime_runs.due(at, true, MAX_WAIT_US, |_, _| false) {
            publish_ime_unknown(output, run, receipt)?;
        }
        if kind == HeldBoundary::FocusChanged || is_closing(kind) {
            if let Some(commit) = self.keyboard_text.finish_packet() {
                publish_text(output, at, receipt, self.active_key_visit.and_then(|visit| visit.generation), None, commit)?;
            }
            self.active_key_visit = None;
        }
        self.keyboard_text.reset();
        match kind {
            HeldBoundary::DeviceRemoved => {
                if let Selection::Removed(device) = selection {
                    self.forget_input_device(device);
                }
            }
            HeldBoundary::HidReportUnavailable => {
                if let Selection::PenDevice(device) = selection {
                    self.hid.reset(Some(device));
                }
            }
            HeldBoundary::InputGap | HeldBoundary::HookUnavailable | HeldBoundary::AdmissionClosed | HeldBoundary::Pause | HeldBoundary::Stop => self.hid.reset(None),
            _ => {}
        }
        match kind {
            HeldBoundary::InputGap | HeldBoundary::HookUnavailable
                | HeldBoundary::AdmissionClosed | HeldBoundary::Pause | HeldBoundary::Stop => {
                self.modifier_knowledge = ModifierKnowledge::from_released(0);
            }
            HeldBoundary::DeviceRemoved => {
                // Keep candidates private until the next verified synchronization.
                self.modifier_knowledge.awaiting_confirmation |= self.modifier_knowledge.known & !self.modifier_knowledge.possibly_hidden;
                self.modifier_knowledge.known = 0;
            }
            HeldBoundary::FocusChanged => self.modifier_knowledge.conceal(self.held.modifiers_and_buttons().0),
            HeldBoundary::RecorderControl => {
                if let Selection::Modifiers(bits) = selection {
                    self.modifier_knowledge.conceal(bits);
                }
            }
            HeldBoundary::SuppressionEnd | HeldBoundary::Synchronization | HeldBoundary::HidReportUnavailable => {}
        }
        let edges = self.held.close(kind, |held| selection.contains(held));
        if kind == HeldBoundary::DeviceRemoved {
            self.modifier_knowledge.awaiting_confirmation &= self.held.modifiers_and_buttons().0;
        }
        if is_closing(kind) {
            output.submit_boundary(at, edges.into_iter().map(|edge| held_row(edge, receipt)).collect())?;
        } else {
            for edge in edges {
                output.submit(at, held_row(edge, receipt))?;
            }
        }
        Ok(())
    }
}

/// Publish a text commit at `at` in the input order.
fn publish_text(
    output: &mut InputWriter, at: SessionTimeUs, receipt: Receipt, generation: Option<FocusGeneration>,
    provider_receipt: Option<SessionTimeUs>, commit: TextCommit,
) -> Result<(), ProbeError> {
    let row = json!({
        "kind": "text_commit", "text": commit.text, "status": commit.status, "provenance": commit.provenance,
        "focus_generation": generation, "admission_epoch": receipt.boundary.epoch,
        "text_edit_receipt_t_us": provider_receipt,
    });
    output.submit(at, row)?;
    Ok(())
}

/// The unknown text of an uncommitted IME run, at its last composing key
/// raised to the published prefix.
fn publish_ime_unknown(output: &mut InputWriter, run: ImeRun, receipt: Receipt) -> Result<(), ProbeError> {
    publish_text(output, output.raised(run.last), receipt, run.generation, None, TextCommit::unknown())
}

fn clean_null_pointer(input: &crate::capture::input::NormalizedInput) -> bool {
    if input.origin.origin != InputOrigin::Unknown || input.correlated.correlation != Correlation::Matched
        || input.pointer.is_none()
    {
        return false;
    }
    let mut raw = false;
    let mut hook = false;
    for slot in input.correlated.slots() {
        match &slot.packet.sample {
            InputSample::RawPointer(pointer) if pointer.device.is_none()
                && !has_promotion(u64::from(pointer.extra_information)) => raw = true,
            InputSample::HookPointer(pointer) if !injected_hook(&slot.packet.sample)
                && !has_promotion(pointer.extra_information) => hook = true,
            _ => return false,
        }
    }
    raw && hook
}

/// A row without raw or promotion evidence: hook records only. Its approval
/// comes from the visit timeline (stage I3, §6.4).
fn hook_only(input: &CorrelatedInput) -> bool {
    input.partners.is_empty() && input.promotion.is_none()
        && matches!(input.first.packet.sample, InputSample::HookKey(_) | InputSample::HookPointer(_))
}

/// The receipt approval of a hook-only record covered by `visit`.
fn hook_approval(visit: Visit, qpc: QpcTick, context: &mut Context<'_>) -> Approval {
    let proof = visit.receipt_proof();
    context.approve_receipt(proof, qpc, qpc).map(|focus| (proof, focus)).ok_or(SuppressionClass::ApprovalUnknown)
}

/// A record received on the Raw Input thread, which stamps it with the
/// receipt-time foreground proof: Raw Input and the optional HID
/// collections (touchpad, multi-axis; `Producer::raw_input`).
fn matched_hardware_down(input: &HeldInput, proof: ForegroundAtReceipt) -> bool {
    matches!(input.first().action, Action::Button { down: true, .. })
        && input.normalized.pointer.is_some_and(|p| p.points.origin == InputOrigin::Hardware)
        && input.normalized.correlated.correlation == Correlation::Matched
        && input.normalized.correlated.slots().any(|slot| matches!(slot.packet.sample, InputSample::RawPointer(_))
            && slot.packet.foreground_at_receipt == Some(proof))
}

#[cfg(feature = "dev-log")]
fn button_decision(row: &Value, permit: bool, linked: bool) -> &'static str {
    if linked { "linked" }
    else if permit { "no_link" }
    else if row.get("repeat").is_some_and(Value::is_null) { "repeat_without_public_down" }
    else if row["repeat"] == true { "repeat_public" }
    else if row["press_unavailable"] == true { "up_without_public_down" }
    else if row["physical_press"] == false { "promotion" }
    else { "no_new_edge" }
}

fn receipt_proven(slot: &PendingInput) -> bool {
    slot.packet.sample.producer().raw_input()
}

/// Publication depends on approval and privacy only; correlation quality is
/// row metadata. A record with raw evidence uses its raw foreground proof.
fn approved_receipt(input: &HeldInput, context: &mut Context<'_>) -> Approval {
    let unknown = SuppressionClass::ApprovalUnknown;
    let input = &input.normalized.correlated;
    let slots = || input.slots();
    let first_raw = slots().find(|slot| receipt_proven(slot));
    let promotion_pen = input.promotion.as_ref().map(|link| link.pen.as_ref());
    let proof = first_raw.map(|slot| slot.packet.as_ref()).or(promotion_pen)
        .and_then(|packet| packet.foreground_at_receipt).ok_or(unknown)?;
    if !slots().filter(|slot| receipt_proven(slot))
        .all(|slot| slot.packet.foreground_at_receipt == Some(proof))
    {
        return Err(unknown);
    }
    let borrowed_pen_qpc = first_raw.is_none().then(|| promotion_pen.map(|pen| pen.receipt.qpc)).flatten();
    let times = || slots().map(|slot| slot.packet.receipt.qpc).chain(borrowed_pen_qpc);
    let first = times().min().ok_or(unknown)?;
    let last = times().max().ok_or(unknown)?;
    let focus = context.approve_receipt(proof, last, first).ok_or(SuppressionClass::NotApproved)?;
    // A pointer or other non-key record needs only the approved process in
    // the foreground at its receipt, as in the hook-only branch. A key keeps
    // requiring a known focus when a hook record is part of it. A historical
    // focus is an ended visit of the receipt's own proof that covered the
    // whole record; a pointer row writes only `proof.window`, and its element
    // query requires the current visit.
    let uses_hook = slots().any(|slot| !receipt_proven(slot));
    let key = matches!(input.first.action, Action::Key(_) | Action::AltGrCompanion)
        || slots().any(|slot| is_key(&slot.packet.sample));
    if key && uses_hook && matches!(focus, ReceiptFocus::Unknown | ReceiptFocus::Historical(_)) {
        return Err(unknown);
    }
    Ok((proof, focus))
}

/// Why `approved_receipt` returned `ApprovalUnknown`, for the development
/// log. It repeats that function's checks without consulting the context;
/// past them only the hook focus check of a key returns that class.
fn raw_unknown_cause(input: &HeldInput) -> UnknownCause {
    let input = &input.normalized.correlated;
    let first_raw = input.slots().find(|slot| receipt_proven(slot));
    let promotion_pen = input.promotion.as_ref().map(|link| link.pen.as_ref());
    let Some(proof) = first_raw.map(|slot| slot.packet.as_ref()).or(promotion_pen).and_then(|packet| packet.foreground_at_receipt)
    else { return UnknownCause::NoForegroundProof };
    if !input.slots().filter(|slot| receipt_proven(slot))
        .all(|slot| slot.packet.foreground_at_receipt == Some(proof))
    {
        return UnknownCause::MixedForeground;
    }
    UnknownCause::HookWithUncertainFocus
}

fn promotion_focus(link: &PenPromotion, proof: ForegroundAtReceipt, context: &mut Context<'_>) -> bool {
    let pen = link.pen.receipt.qpc;
    let pointer = link.pointer.receipt.qpc;
    context.approve_receipt(proof, pen.max(pointer), pen.min(pointer))
        .is_some_and(|focus| !matches!(focus, ReceiptFocus::Unknown | ReceiptFocus::Historical(_)))
}

fn reference_key() -> Option<[u8; 32]> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

    let mut key = [0; 32];
    // SAFETY: `key` is a writable buffer of the passed length that outlives
    // the call; a null algorithm handle is valid with the system RNG flag.
    let status = unsafe {
        BCryptGenRandom(std::ptr::null_mut(), key.as_mut_ptr(), key.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    (status == 0).then_some(key)
}

/// One text-edit commit lost at `at`.
fn text_loss(reason: LossReason, at: SessionTimeUs) -> LossEvidence {
    LossEvidence::ordinary(reason, Some(LossProducer::TextEdit), std::num::NonZeroU64::MIN, at, at)
}

fn is_closing(reason: HeldBoundary) -> bool {
    matches!(reason, HeldBoundary::AdmissionClosed | HeldBoundary::Pause | HeldBoundary::Stop)
}

/// A synthetic edge carries the key, button and device fields of an
/// ordinary row of its kind (INP-13).
fn held_row(edge: SyntheticHeldEdge, receipt: Receipt) -> Value {
    let down = edge.edge.down;
    let identity = edge.edge.identity;
    let device = Evidence::from_option(identity.device, UnavailableReason::NotObserved);
    let mut row = json!({
        "synthetic": true, "boundary": edge.reason, "device": device, "admission_epoch": receipt.boundary.epoch,
    });
    let pointer = if down { "pointer_down" } else { "pointer_up" };
    match identity.holding {
        Holding::Key { vk, scan, .. } => {
            row["kind"] = json!(if down { "key_down" } else { "key_up" });
            row["vk"] = json!(vk);
            row["scan"] = json!(scan.map(ScanCode::folded));
            row["scan_prefix"] = json!(scan.map(|scan| scan.prefix));
            row["raw_input"] = Value::Null;
            row["keyboard_hook"] = Value::Null;
            row["mods"] = json!([]);
            row["mods_known"] = json!([]);
        }
        Holding::Button { logical, physical } => {
            row["kind"] = json!(pointer);
            row["button"] = json!(logical);
            row["button_physical"] = json!(Evidence::from_option(physical, UnavailableReason::NotObserved));
        }
        Holding::PromotedPenPointer { logical, cursor_id } => {
            row["kind"] = json!(pointer);
            row["button"] = json!(logical);
            row["pen_promotion"] = json!(true);
            row["cursor_id"] = json!(Evidence::Observed(cursor_id));
        }
        Holding::PenTip { link } => {
            row["kind"] = json!(if down { "pen_down" } else { "pen_up" });
            row["link"] = json!(link);
        }
    }
    row
}

/// A log-only sub-reason of `SuppressionClass::ApprovalUnknown`; the
/// serialized class is unchanged.
#[derive(Clone, Copy, Debug)]
enum UnknownCause {
    NoForegroundProof,
    MixedForeground,
    HookPending,
    HookUnknown,
    HookApprovalFailed,
    HookWithUncertainFocus,
}

impl UnknownCause {
    const ALL: [Self; 6] = [
        Self::NoForegroundProof, Self::MixedForeground, Self::HookPending, Self::HookUnknown,
        Self::HookApprovalFailed, Self::HookWithUncertainFocus,
    ];
}

type CauseCounts = [u64; UnknownCause::ALL.len()];

fn format_causes(counts: &CauseCounts) -> String {
    UnknownCause::ALL.iter().zip(counts).filter(|(_, count)| **count != 0)
        .map(|(cause, count)| format!("{cause:?}={count}")).collect::<Vec<_>>().join(" ")
}

/// A run of suppressed input slots, ended by a published input or a closing boundary.
struct SuppressedRun {
    start: SessionTimeUs,
    /// The class and cause of the first slot.
    class: SuppressionClass,
    cause: Option<UnknownCause>,
    /// Whether the started line was written: a run longer than `LONG_US`.
    announced: bool,
    classes: BTreeMap<SuppressionClass, u64>,
    causes: CauseCounts,
}

impl SuppressedRun {
    fn announce(&mut self) {
        self.announced = true;
        devlog!("gate", "suppressed interval started at_us={} class={:?} cause={:?}", self.start.0, self.class, self.cause);
    }

    fn slots(&self) -> u64 {
        self.classes.values().sum()
    }
}

/// The short runs of one class and first cause since the last summary.
struct ShortRuns {
    class: SuppressionClass,
    cause: Option<UnknownCause>,
    count: u64,
    slots: u64,
    total_us: i64,
    max_us: i64,
}

/// Short suppressed runs (A7.5): the first of a sequence in full, then one
/// summary line per second with per class and cause counts and durations.
#[derive(Default)]
struct ShortRunLog {
    groups: Vec<ShortRuns>,
    /// The start of the first and the end of the last summarized run.
    from: Option<SessionTimeUs>,
    to: Option<SessionTimeUs>,
    window_start: Option<SessionTimeUs>,
    previous: Option<SessionTimeUs>,
}

impl ShortRunLog {
    /// A short run that ended at `end`. False when it starts a new sequence,
    /// so the caller writes it in full.
    fn note(&mut self, run: &SuppressedRun, end: SessionTimeUs) -> bool {
        let window = SuppressionLog::SUMMARY_US;
        let quiet = self.previous.replace(end).is_none_or(|previous| end.0.saturating_sub(previous.0) >= window);
        if quiet {
            self.flush();
            self.window_start = Some(end);
            return false;
        }
        let duration = end.0.saturating_sub(run.start.0);
        let key = (run.class, run.cause.map(|cause| cause as usize));
        let index = self.groups.iter().position(|group| (group.class, group.cause.map(|cause| cause as usize)) == key)
            .unwrap_or_else(|| {
                self.groups.push(ShortRuns { class: run.class, cause: run.cause, count: 0, slots: 0, total_us: 0, max_us: 0 });
                self.groups.len() - 1
            });
        let group = &mut self.groups[index];
        group.count += 1;
        group.slots = group.slots.saturating_add(run.slots());
        group.total_us = group.total_us.saturating_add(duration);
        group.max_us = group.max_us.max(duration);
        self.from.get_or_insert(run.start);
        self.to = Some(end);
        if self.window_start.is_some_and(|start| end.0.saturating_sub(start.0) >= window) {
            self.flush();
            self.window_start = Some(end);
        }
        true
    }

    fn flush(&mut self) {
        if self.groups.is_empty() {
            return;
        }
        let groups = self.groups.drain(..).map(|group| format!("{:?}/{:?} count={} slots={} total_us={} max_us={}",
            group.class, group.cause, group.count, group.slots, group.total_us, group.max_us)).collect::<Vec<_>>();
        devlog!("gate", "short suppressed intervals since last summary: from_us={} to_us={} {}",
            self.from.take().map_or(0, |at| at.0), self.to.take().map_or(0, |at| at.0), groups.join(", "));
    }
}

/// Development log of input suppression: per-cause `ApprovalUnknown`
/// counts in at most one summary line per second; a started and an ended
/// line for each suppressed run longer than `LONG_US`, and for the first
/// short run of a sequence; the other short runs in a per-second summary
/// (A7.5). It never changes a decision.
#[derive(Default)]
struct SuppressionLog {
    /// Counts since the last summary line.
    pending: CauseCounts,
    summarized: Option<SessionTimeUs>,
    run: Option<SuppressedRun>,
    short: ShortRunLog,
}

impl SuppressionLog {
    const SUMMARY_US: i64 = 1_000_000;
    /// A run longer than this is always logged in full.
    const LONG_US: i64 = 1_000_000;

    fn suppress(&mut self, class: SuppressionClass, cause: Option<UnknownCause>, at: SessionTimeUs) {
        if !crate::devlog::ENABLED {
            return;
        }
        let run = self.run.get_or_insert_with(|| SuppressedRun {
            start: at, class, cause, announced: false, classes: BTreeMap::new(), causes: CauseCounts::default(),
        });
        if !run.announced && at.0.saturating_sub(run.start.0) > Self::LONG_US {
            // Earlier summaries first, so the lines stay in time order.
            self.short.flush();
            run.announce();
        }
        *run.classes.entry(class).or_default() += 1;
        let Some(cause) = cause else { return };
        run.causes[cause as usize] += 1;
        self.pending[cause as usize] += 1;
        if self.summarized.is_none_or(|last| at.0.saturating_sub(last.0) >= Self::SUMMARY_US) {
            devlog!("gate", "approval unknown at_us={} {}", at.0, format_causes(&self.pending));
            self.pending = CauseCounts::default();
            self.summarized = Some(at);
        }
    }

    fn end(&mut self, at: SessionTimeUs) {
        if !crate::devlog::ENABLED {
            return;
        }
        let Some(mut run) = self.run.take() else { return };
        let duration = at.0.saturating_sub(run.start.0);
        if !run.announced {
            if duration <= Self::LONG_US && self.short.note(&run, at) {
                return;
            }
            if duration > Self::LONG_US {
                self.short.flush();
            }
            run.announce();
        }
        devlog!("gate", "suppressed interval ended at_us={} duration_us={} classes={:?} approval_unknown=[{}]",
            at.0, duration, run.classes, format_causes(&run.causes));
    }

    /// Write the pending short-run summary, at a closing boundary.
    fn flush(&mut self) {
        if crate::devlog::ENABLED {
            self.short.flush();
        }
    }
}

impl Drop for SuppressionLog {
    fn drop(&mut self) {
        if !crate::devlog::ENABLED {
            return;
        }
        self.short.flush();
        if let Some(run) = &mut self.run && !run.announced {
            run.announce();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::{
        capture::input::{PhysicalHeld, test_support::{collected, observe_packet}},
        protocol::{WindowId, ipc::{HidReport, HidReportResult, ProcessInstance}},
    };

    #[test]
    fn r17_elevated_split_pair_and_closing_cut() {
        use crate::capture::input::{InputMatcher, InputStep, NormalizedInput, test_support::{hook_key, pending, raw_key}};
        use crate::protocol::ipc::Producer;
        for (before, survives) in [(99, false), (100, false), (101, false), (102, true)] {
            let (mut lanes, _journal) = crate::platform::windows::still_rows::StillJournal::new(1, Default::default());
            let mut requests = ProvisionalRequests::new(BTreeMap::new(), lanes.pop().unwrap());
            let mut gate = Gate::new(Vec::new());
            let mut matcher = InputMatcher::new();
            for (sample, at) in [(raw_key(0x41, 0x1e, 0), 100), (hook_key(0x41, 0x1e, 0), 101)] {
                let packet = collected(sample, at, None);
                let record = pending(packet.clone());
                matcher.push(packet, record.admission, record.time, None, |_| None,
                    |_| (record.monitor, record.geometry), (record.monitor, record.geometry), |_| {}).expect("id");
            }
            for producer in Producer::ALL { matcher.progress(producer, SessionTimeUs(102)); }
            let Some(InputStep::Record(row)) = matcher.ready(SessionTimeUs(102)) else { panic!("pair delayed") };
            assert_eq!(row.correlation, Correlation::Matched);
            assert_eq!(Gate::covered(&row, SessionTimeUs(before)), survives);
            let input = PhysicalHeld::default().observe(NormalizedInput::new(row, false, |_, _| None));
            gate.push(ClassifiedControlInput { input, disposition: ControlDisposition::Application, boundary: None }, &mut requests);
            gate.retain_prefix(SessionTimeUs(before), SessionTimeUs(110), None, &mut requests);
            assert_eq!(!gate.slots.is_empty(), survives);
        }
    }

    #[test]
    fn r17_action_gate_without_floor() {
        let at = SessionTimeUs(1);
        let visit = crate::platform::windows::context::tests::visit(1,1,1,0);
        let ready = ReceiptFocus::Classified(visit, TextTarget::NonText, Some(QpcTick(1)));
        assert!(!Gate::wait_focus(ReceiptFocus::Pending(visit), MAX_WAIT_US));
        for elapsed in [0, 1, 99_999, 100_000] {
            assert!(!Gate::wait_focus(ready, elapsed));
            assert!(Gate::wait_focus(ReceiptFocus::Pending(visit), elapsed));
            assert!(!Gate::wait_commit(elapsed, Some(SessionTimeUs(2)), at, false));
            assert!(Gate::wait_commit(elapsed, Some(at), at, false));
            assert!(!Gate::wait_commit(elapsed, None, at, true));
            assert!(!Gate::wait_focus(ReceiptFocus::Unknown, elapsed));
        }
        assert!(!Gate::wait_commit(MAX_WAIT_US, None, at, false));
    }

    #[test]
    fn confirmed_text_overflow_leaves_ime_runs_untouched() {
        use crate::protocol::{AdmissionEpoch, ClockOrigin, FocusGeneration, QpcFrequency, QpcTick};
        use crate::session::AdmissionBoundary;
        let mut gate = Gate::new(Vec::new());
        let clock = ClockOrigin { origin_qpc: QpcTick(100),
            qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
        let boundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: clock.origin_qpc, time: SessionTimeUs(0) };
        let receipt = Receipt { clock, boundary, qpc: QpcTick(200), tick_anchor: None };
        let oldest = FocusGeneration(1);
        let newest = FocusGeneration(MAX_CONFIRMED_TEXT as u64 + 1);
        assert!(gate.ime_runs.compose(Some(oldest), SessionTimeUs(1), MAX_WAIT_US).is_none());
        assert!(gate.ime_runs.compose(Some(newest), SessionTimeUs(2), MAX_WAIT_US).is_none());
        for index in 1..=MAX_CONFIRMED_TEXT + 1 {
            let at = QpcTick(100 + index as i64);
            let visit = crate::platform::windows::context::tests::visit(index as u64, 1, 1, 100);
            gate.stage_confirmed(ConfirmedText { visit, revision: 1, source_read: None,
                callback_at: at, observed_at: at, text: String::new(), valid: true }, receipt);
        }
        assert!(gate.ime_runs.commit(oldest, SessionTimeUs(1), MAX_WAIT_US));
        assert!(gate.ime_runs.commit(newest, SessionTimeUs(MAX_CONFIRMED_TEXT as i64 + 1), MAX_WAIT_US));
        assert!(gate.outcomes.ordinary.is_empty());
        assert!(gate.confirmed_text.iter().map(|(at, _)| at.0).eq(2..=MAX_CONFIRMED_TEXT as i64 + 1));
    }

    /// A precision touchpad report (optional HID producer) with or without
    /// its receipt-time foreground proof.
    fn touchpad_report(proof: bool) -> HeldInput {
        let report = HidReport {
            device: DeviceId(2), usage_page: Some(0x0D), usage: Some(5), sub_index: 0, report_id: None,
            result: HidReportResult::NoRelevantFields,
        };
        let mut packet = collected(InputSample::Hid(report), 100, None);
        assert_eq!(packet.sample.producer(), Producer::OptionalHid);
        packet.foreground_at_receipt = proof.then_some(ForegroundAtReceipt {
            window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 }, focus: None,
        });
        observe_packet(&mut PhysicalHeld::default(), packet)
    }

    #[test]
    fn full_gate_evicts_oldest_even_for_the_closing_boundary() {
        let (mut lanes, _journal) = crate::platform::windows::still_rows::StillJournal::new(1, Default::default());
        let mut requests = ProvisionalRequests::new(BTreeMap::new(), lanes.pop().unwrap());
        let mut gate = Gate::new(Vec::new());
        use crate::capture::{input::ProvisionalInputChange, observation::ProvisionalInputObservation};
        use crate::protocol::ObservationId;
        let mut input = touchpad_report(true);
        let first = &mut input.normalized.correlated.first;
        let proof = first.packet.foreground_at_receipt.unwrap();
        let request = ProvisionalInputObservation {
            id: ObservationId(1), admission: first.admission, time: first.time,
            kind: ProvisionalInputKind::PreAction, geometry: Evidence::Unavailable(UnavailableReason::NotObserved),
            device: None, foreground_at_receipt: Some(proof),
        };
        first.observation = Some(request.id);
        requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
        let mut probe = touchpad_report(true);
        probe.normalized.correlated.first.observation = Some(request.id);
        assert_eq!(requests.choose(&probe, request.geometry, proof, request.kind), Some(request.id));
        gate.push(ClassifiedControlInput {
            input, disposition: ControlDisposition::Application, boundary: None,
        }, &mut requests);
        let device = DeviceId(2);
        gate.touchpads.devices.insert(device);
        gate.boundary(SessionTimeUs(101), HeldBoundary::DeviceRemoved, Selection::Removed(device), &mut requests);
        for at in 102..100 + MAX_SLOTS as i64 {
            gate.boundary(SessionTimeUs(at), HeldBoundary::InputGap, Selection::All, &mut requests);
        }
        let visit = crate::platform::windows::context::tests::visit(1, 1, 1, 1);
        let last = SessionTimeUs(100 + MAX_SLOTS as i64);
        gate.synchronize(last, visit, 0, 0, Vec::new(), &mut requests);
        assert_eq!(gate.touchpads.sole(), Some(device));
        gate.boundary(SessionTimeUs(last.0 + 1), HeldBoundary::InputGap, Selection::All, &mut requests);
        assert_eq!(requests.choose(&probe, request.geometry, proof, request.kind), None);
        assert!(!gate.overflowed());
        assert_eq!(gate.touchpads.sole(), Some(device));
        assert_eq!(gate.slots.len(), MAX_SLOTS);
        assert_eq!(gate.first_slot(), Some(SessionTimeUs(102)));
        assert_eq!(gate.unresolved_before(), Some(SessionTimeUs(102)));
        assert!(gate.outcomes.ordinary.is_empty());
        assert!(matches!(&gate.slots[MAX_SLOTS - 2], Slot::Synchronization { at, .. } if *at == last));
        gate.boundary(SessionTimeUs(last.0 + 2), HeldBoundary::Stop, Selection::All, &mut requests);
        assert_eq!(gate.first_slot(), Some(SessionTimeUs(103)));
        assert!(matches!(gate.slots.back(), Some(Slot::Boundary { kind: HeldBoundary::Stop, .. })));
    }

    /// An optional HID record supplies the proof like Raw Input; without one
    /// it stays `NoForegroundProof`.
    #[test]
    fn optional_hid_receipt_proof() {
        assert!(matches!(raw_unknown_cause(&touchpad_report(true)), UnknownCause::HookWithUncertainFocus));
        assert!(matches!(raw_unknown_cause(&touchpad_report(false)), UnknownCause::NoForegroundProof));
    }
}

#[cfg(test)]
#[path = "pointer_837_tests.rs"]
mod pointer_837_tests;

#[cfg(all(test, feature="dev-log"))]
pub(in crate::platform::windows) use pointer_837_tests::compare_native_gate;
