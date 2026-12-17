use std::{collections::{BTreeMap, BTreeSet}, sync::Arc};

use crate::{
    capture::observation::{ProvisionalInputKind, ProvisionalInputObservation},
    package::outcome::{LossCount, LossEvidence, LossRange, LossReason, LossScope},
    protocol::{
        AdmissionEpoch, DeviceId, Evidence, GeometryId, MessageTickAnchor, MonitorId, ObservationId, PhysicalPoint, QpcTick, RecordTime, RequestId,
        SessionTimeUs, SourceSequence, UnavailableReason,
        ipc::{CollectedInput, HookKey, InputSample, Producer, RawKey, Receipt},
    },
    util::raise,
};

use super::{
    Action, Button, HeldSynchronization, Motion, PendingInput, ScanCode, WheelAxis, normalize,
    normalize::{LLKHF_UP, PROMOTED_TOUCH, RI_KEY_BREAK, VK_PACKET, promoted},
};

pub(crate) const MATCH_WINDOW_US: i64 = 20_000;
const MAX_PENDING: usize = 1_024;
/// A wheel run is decided after this many records, as if it ended there, so a
/// continuously spinning wheel cannot hold the bounded prefix.
const MAX_WHEEL_RUN: usize = 32;

/// Correlation quality is evidence metadata on a row. It never decides
/// whether a transition is published (remediation plan §6.3, stage I1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Correlation {
    Matched,
    MissingScan,
    Ambiguous,
    Unmatched,
    /// A candidate window crosses a recorded gap, barrier or device removal.
    Discontinuous,
}

/// The connected component of an ambiguous key or button row: one row per raw
/// record, with every hook of the component consumed by it. An ambiguous wheel
/// run instead has one row per hook record and consumes its raw records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cluster {
    pub raw: u32,
    pub hooks: u32,
    /// Every hook carries an injection flag and every raw record has a NULL
    /// device handle (INP-7 precedence for the whole component).
    pub injected: bool,
    /// Hooks beyond the raw record count. Only the component's first row
    /// carries them, so they are counted once.
    pub excess_hooks: u32,
}

pub(crate) struct CorrelatedInput {
    /// Reporting receipt: Raw for matched transitions, Hook for motion.
    pub first: PendingInput,
    pub partners: Vec<PendingInput>,
    pub correlation: Correlation,
    pub promotion: Option<PenPromotion>,
    pub cluster: Option<Cluster>,
    /// Records consumed by this row without a row of their own: the hooks of
    /// an ambiguous key or button cluster, the raw records of an ambiguous
    /// wheel run. Independent raw motion keeps its own approval path.
    pub absorbed: Vec<PendingInput>,
}

impl CorrelatedInput {
    /// A logical key has one source sample and at most one opposite-provider match.
    pub fn keyboard_witnesses(&self) -> (Option<RawKey>, Option<HookKey>) {
        let mut raw_input = None;
        let mut keyboard_hook = None;
        for slot in self.slots() {
            match slot.packet.sample {
                InputSample::RawKey(key) => raw_input = Some(key),
                InputSample::HookKey(key) => keyboard_hook = Some(key),
                _ => {}
            }
        }
        (raw_input, keyboard_hook)
    }

    /// The row's own records: the first and its partners.
    pub fn slots(&self) -> impl Iterator<Item = &PendingInput> {
        std::iter::once(&self.first).chain(&self.partners)
    }

    /// Every record this row accounts for: its own and the absorbed hooks.
    pub fn records(&self) -> impl Iterator<Item = &PendingInput> {
        self.slots().chain(&self.absorbed)
    }
}

#[derive(Clone)]
pub(crate) struct PenPromotion {
    pub pen: Arc<CollectedInput>,
    pub pointer: Arc<CollectedInput>,
    pub gap_us: i64,
}

/// A typed, ranged loss of one producer's records. It both delimits the
/// matcher's continuity intervals and becomes one input `gap` ledger entry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InputGap {
    pub producer: Producer,
    pub reason: LossReason,
    pub count: LossCount,
    pub range: LossRange,
}

impl InputGap {
    /// One logical record lost locally at `at`.
    pub fn logical(producer: Producer, reason: LossReason, at: SessionTimeUs) -> Self {
        Self {
            producer, reason, count: LossCount::Known(std::num::NonZeroU64::MIN),
            range: LossRange { first_t_us: at, last_t_us: at, source_seq: None, qpc: None },
        }
    }

    /// The receipt of the first lost record.
    pub fn first(&self) -> SessionTimeUs {
        self.range.first_t_us
    }

    /// The receipt of the last lost record.
    pub fn last(&self) -> SessionTimeUs {
        self.range.last_t_us
    }

    /// Merge a loss with the same producer and reason.
    pub fn merge(self, other: Self) -> Self {
        Self { count: self.count.merge(other.count), range: self.range.merge(other.range), ..self }
    }

    pub fn evidence(&self) -> LossEvidence {
        LossEvidence {
            reason: self.reason, producer: Some(self.producer.into()), count: self.count,
            scope: LossScope::Ordinary(self.range),
        }
    }
}

pub(crate) struct Discarded {
    pub pending: Vec<PendingInput>,
    pub decided: Vec<CorrelatedInput>,
    pub gaps: Vec<InputGap>,
}

pub(crate) enum InputStep {
    Record(CorrelatedInput),
    Gap(InputGap),
    DeviceRemoved { id: DeviceId, at: SessionTimeUs },
    Synchronize { state: HeldSynchronization, at: SessionTimeUs },
    /// Admitted records at a closing boundary whose candidate windows no
    /// producer progress covers. They are resolved as `producer_stall` (§6.3)
    /// over a range that starts at the last producer progress, `since`.
    Undecidable { records: Vec<PendingInput>, since: SessionTimeUs },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    time: SessionTimeUs,
    qpc: i64,
    producer: usize,
    source: SourceSequence,
    part: u8,
}

const PRODUCERS: usize = Producer::ALL.len();

/// Raw Input records carry the receipt-time foreground proof; edges join
/// them only with hook records.
fn raw_side(order: Order) -> bool {
    Producer::ALL.get(order.producer).is_some_and(|producer| producer.raw_input())
}

/// When a record may be decided.
#[derive(Clone, Copy)]
enum Decision {
    /// Every producer receipt strictly below this bound is known.
    Ready(SessionTimeUs),
    /// A closing boundary admits records at or below `limit`. A record is
    /// decided when every producer has closed or progressed past
    /// `min(t + window, limit)`; otherwise it is undecidable.
    Closing(SessionTimeUs),
}

/// Owns the bounded local native input prefix. All records strictly before
/// the minimum certified producer receipt bound are known or represented by gaps.
pub(crate) struct InputMatcher {
    #[cfg(test)]
    reference_mode: bool,
    // Test only: transition candidate radius and hold after a unique pair.
    #[cfg(test)]
    pub(crate) probe_wait: Option<(i64, i64)>,
    #[cfg(test)]
    pub(crate) probe_raw_release: bool,
    #[cfg(test)]
    pub(crate) probe_joint: bool,
    #[cfg(test)]
    probe_wheel_limit: usize,
    #[cfg(test)]
    pub(crate) probe_decided_motion: usize,
    #[cfg(feature="dev-log")]
    pub(crate) wheel_counts: [usize; 4], // early single, early multi, expiry, closing
    #[cfg(all(test,feature="dev-log"))]
    pub(crate) probe_skip_wheel_wait: bool,
    #[cfg(test)]
    multi_only: bool,
    #[cfg(all(test,feature="dev-log"))]
    pub(crate) probe_split_singletons: bool,
    #[cfg(feature="dev-log")]
    pub(crate) sequence_runs: usize,
    #[cfg(feature="dev-log")]
    transition_ticks: [usize; 3], // equal, different, incomplete
    #[cfg(all(test,feature="dev-log"))]
    pub(crate) probe_wait_reason: Option<(&'static str,usize,i64)>,
    #[cfg(test)]
    pub(crate) probe_individual_expiry: bool,
    #[cfg(test)]
    pub(crate) probe_relative_run: bool,
    // Synthetic WM_INPUT identity, supplied only as each Raw packet arrives.
    #[cfg(test)]
    pub(crate) probe_cycles: BTreeMap<SourceSequence, u64>,
    slots: BTreeMap<Order, PendingInput>,
    /// Rows of decided components that wait for earlier records.
    decided: BTreeMap<Order, CorrelatedInput>,
    removals: BTreeMap<Order, DeviceId>,
    synchronization: Option<(Order, HeldSynchronization)>,
    gaps: BTreeMap<(usize, LossReason), InputGap>,
    gap_barrier: Option<SessionTimeUs>,
    bounds: [Option<SessionTimeUs>; PRODUCERS],
    /// Producers whose final progress was received: no later record can arrive.
    closed: bool,
    next_id: u64,
    pen: PenAssociation,
}

/// Pen tip transitions and their certain association with promoted pointer
/// records: each contact's tip state, the links decided ahead of their
/// peer's row, and the records that can no longer form a unique link.
#[derive(Default)]
struct PenAssociation {
    tips: BTreeMap<(DeviceId, u16), bool>,
    links: BTreeMap<Order, PenPromotion>,
    ambiguous: BTreeSet<Order>,
    /// The last continuity-uncertain report of each pen device.
    uncertain: BTreeMap<DeviceId, SessionTimeUs>,
}

impl PenAssociation {
    /// A loss or barrier ends every tip state and link.
    fn forget_links(&mut self) {
        self.tips.clear();
        self.links.clear();
    }

    /// A removed device ends its own tip state and every link.
    fn forget_device(&mut self, id: DeviceId) {
        self.tips.retain(|(device, _), _| *device != id);
        self.uncertain.remove(&id);
        self.links.clear();
    }

    /// A report of `device` at `at` whose contact continuity is uncertain.
    /// `false` when the bounded table is full; the caller then invalidates.
    fn note_uncertain(&mut self, device: DeviceId, at: SessionTimeUs) -> bool {
        self.tips.retain(|(tip_device, _), _| *tip_device != device);
        self.uncertain.retain(|_, last| at.0.saturating_sub(last.0) <= 2 * MATCH_WINDOW_US);
        if self.uncertain.len() < MAX_PENDING || self.uncertain.contains_key(&device) {
            self.uncertain.insert(device, at);
            true
        } else {
            false
        }
    }

    /// Record one contact's tip state: the new state when it changed.
    fn tip(&mut self, device: DeviceId, link: u16, down: bool) -> Option<bool> {
        let key = (device, link);
        if self.tips.len() >= MAX_PENDING && !self.tips.contains_key(&key) {
            self.tips.clear();
        }
        self.tips.insert(key, down).filter(|prior| *prior != down).map(|_| down)
    }

    /// An uncertain report of `device` lies within the match window of `at`.
    fn uncertain_near(&self, device: DeviceId, at: SessionTimeUs) -> bool {
        self.uncertain.get(&device).is_some_and(|last| last.0.abs_diff(at.0) <= MATCH_WINDOW_US as u64)
    }

    /// Keep a certain link for the row of `peer`.
    fn link(&mut self, peer: Order, link: PenPromotion) {
        self.links.insert(peer, link);
    }

    /// Take the link kept for the row of `order`.
    fn take_link(&mut self, order: &Order) -> Option<PenPromotion> {
        self.links.remove(order)
    }

    fn mark_ambiguous(&mut self, orders: impl IntoIterator<Item = Order>) {
        self.ambiguous.extend(orders);
    }

    fn is_ambiguous(&self, order: &Order) -> bool {
        self.ambiguous.contains(order)
    }

    /// A record left the matcher.
    fn retire(&mut self, order: &Order) {
        self.ambiguous.remove(order);
    }

    /// Every pending record was discarded.
    fn discard(&mut self) {
        self.links.clear();
        self.ambiguous.clear();
    }
}

impl InputMatcher {
    #[cfg(test)]
    pub(crate) fn reference() -> Self {
        Self { reference_mode: true, ..Self::multi_baseline() }
    }

    #[cfg(test)]
    pub(crate) fn multi_baseline() -> Self {
        Self { multi_only: true, ..Self::new() }
    }

    // Change only wheel eligibility. All other decisions use shipping code.
    #[cfg(test)]
    pub(crate) fn wheel_baseline() -> Self {
        Self { probe_wheel_limit: 0, ..Self::new() }
    }

    #[cfg(test)]
    pub(crate) fn wheel_single() -> Self {
        Self { probe_wheel_limit: 2, ..Self::new() }
    }

    fn transition_wait(&self) -> Option<(i64, i64)> {
        #[cfg(test)]
        if self.reference_mode { return self.probe_wait; }
        Some((MATCH_WINDOW_US, 0))
    }

    fn early_transitions(&self) -> bool {
        #[cfg(test)]
        if self.reference_mode { return self.probe_joint; }
        true
    }

    pub fn new() -> Self {
        Self {
            slots: BTreeMap::new(), decided: BTreeMap::new(), removals: BTreeMap::new(),
            synchronization: None, gaps: BTreeMap::new(), gap_barrier: None, bounds: [None; PRODUCERS], closed: false,
            #[cfg(test)]
            reference_mode: false,
            #[cfg(test)]
            probe_wait: None,
            #[cfg(test)]
            probe_raw_release: false,
            #[cfg(test)]
            probe_joint: false,
            #[cfg(test)]
            probe_wheel_limit: MAX_WHEEL_RUN,
            #[cfg(test)]
            probe_decided_motion: 0,
            #[cfg(feature="dev-log")]
            wheel_counts: [0; 4],
            #[cfg(all(test,feature="dev-log"))]
            probe_skip_wheel_wait: false,
            #[cfg(test)]
            multi_only: false,
            #[cfg(all(test,feature="dev-log"))]
            probe_split_singletons: false,
            #[cfg(feature="dev-log")]
            sequence_runs: 0,
            #[cfg(feature="dev-log")]
            transition_ticks: [0; 3],
            #[cfg(all(test,feature="dev-log"))]
            probe_wait_reason: None,
            #[cfg(test)]
            probe_individual_expiry: false,
            #[cfg(test)]
            probe_relative_run: false,
            #[cfg(test)]
            probe_cycles: BTreeMap::new(),
            next_id: 0, pen: PenAssociation::default(),
        }
    }

    pub fn reopen(&mut self) {
        *self = Self { next_id: self.next_id, ..Self::new() };
    }

    /// Producer progress, or coverage of its receipts by a recorded blind
    /// interval. Bounds never move backward.
    pub fn progress(&mut self, producer: Producer, before: SessionTimeUs) {
        let bound = &mut self.bounds[producer.index()];
        raise(bound, before);
    }

    /// Every producer has delivered its final records: the helper drained and
    /// exited normally. Decisions after this are exact (§6.3).
    pub fn close_producers(&mut self) {
        self.closed = true;
    }

    pub fn gap(&mut self, gap: InputGap) {
        self.pen.forget_links();
        self.gaps.entry((gap.producer.index(), gap.reason))
            .and_modify(|pending| *pending = pending.merge(gap))
            .or_insert(gap);
    }

    /// Return whether a pending removal was lost, invalidating the device inventory.
    pub fn remove_device(&mut self, id: DeviceId, receipt: Receipt, time: SessionTimeUs) {
        self.pen.forget_device(id);
        let producer = Producer::DeviceNotifications;
        if self.removals.len() == crate::protocol::ipc::MAX_INPUT_DEVICES { self.removals.pop_first(); }
        self.removals.insert(Order {
            time, qpc: receipt.qpc.0, producer: producer.index(), source: receipt.sequence, part: 0,
        }, id);
    }

    pub fn stage_synchronization(&mut self, qpc: QpcTick, at: SessionTimeUs, state: HeldSynchronization) {
        let order = Order { time: at, qpc: qpc.0, producer: PRODUCERS, source: SourceSequence(0), part: 0 };
        self.synchronization = Some((order, state));
    }

    pub fn discard_stale_synchronization(&mut self, through: SessionTimeUs) {
        if self.synchronization.is_some_and(|(order, _)| order.time <= through) {
            self.synchronization = None;
        }
    }

    /// The provisional creator runs on the actual receipt path before a
    /// matching-confidence, thinning, hotkey, or approval decision.
    pub fn push(
        &mut self,
        packet: CollectedInput,
        admission: AdmissionEpoch,
        time: RecordTime,
        tick_anchor: Option<MessageTickAnchor>,
        fallback_scan: impl FnOnce(u16) -> Option<ScanCode>,
        pointer_route: impl Fn(PhysicalPoint) -> (Evidence<MonitorId>, Evidence<GeometryId>),
        window_route: (Evidence<MonitorId>, Evidence<GeometryId>),
        mut stage: impl FnMut(ProvisionalInputChange),
    ) -> Result<(), InputIdExhausted> {
        let producer = packet.sample.producer();
        let parts = normalize::parts(&packet, fallback_scan);
        if let InputSample::Hid(report) = &packet.sample && super::pen::continuity_uncertain(report)
            && !self.pen.note_uncertain(report.device, time.recv_t_us)
        {
            self.invalidate_through(time.recv_t_us);
        }
        let pen_transition = if let InputSample::Hid(report) = &packet.sample
            && let Some((link, down)) = super::pen::tip(report)
        {
            self.pen.tip(report.device, link, down)
        } else {
            None
        };
        let device = match &packet.sample {
            InputSample::RawKey(key) => key.device,
            InputSample::RawPointer(pointer) => pointer.device,
            InputSample::Hid(report) => Some(report.device),
            _ => None,
        };
        let packet = Arc::new(packet);
        let point = match packet.sample {
            InputSample::HookPointer(hook) => Some(hook.point),
            _ => packet.position_at_receipt,
        };
        // One original display snapshot for every part of this packet.
        let route = point.filter(|_| !matches!(packet.sample, InputSample::RawKey(_) | InputSample::HookKey(_)))
            .map(pointer_route).unwrap_or((
                Evidence::Unavailable(UnavailableReason::NotObserved),
                Evidence::Unavailable(UnavailableReason::NotObserved),
            ));
        for (part, action) in parts.into_iter().enumerate().filter_map(|(part, action)| {
            action.map(|action| (part as u8, action))
        }) {
            self.next_id = self.next_id.checked_add(1).filter(|id| *id < (1 << 63)).ok_or(InputIdExhausted)?;
            let id = RequestId(self.next_id);
            let kind = match action {
                Action::Motion(Motion::HookPoint) => Some(ProvisionalInputKind::PreMotion),
                Action::Hid if pen_transition == Some(true) => Some(ProvisionalInputKind::PreAction),
                Action::Key(key) if key.down => Some(ProvisionalInputKind::PreAction),
                Action::Button { down: true, .. } => Some(ProvisionalInputKind::PreAction),
                Action::Wheel { axis, .. } => Some(ProvisionalInputKind::Scroll { axis }),
                Action::Button { down: false, .. } | Action::Key(_) => Some(ProvisionalInputKind::Next),
                Action::Hid if pen_transition == Some(false) => Some(ProvisionalInputKind::Next),
                _ => None,
            };
            let (monitor, geometry) = if matches!(action, Action::Key(_)) {
                window_route
            } else {
                route
            };
            let observation = kind.map(|kind| ProvisionalInputObservation {
                id: ObservationId(id.0),
                admission,
                time,
                kind,
                foreground_at_receipt: packet.foreground_at_receipt,
                geometry,
                device,
            });
            if self.slots.len() == MAX_PENDING {
                // IDs follow arrival. Order follows receipt time across independent producers.
                let oldest = self.slots.iter().min_by_key(|(_, input)| input.id.0)
                    .map(|(order, _)| *order).expect("full matcher");
                let lost = self.take_slot(oldest).expect("oldest pending input");
                if let Some(id) = lost.observation {
                    stage(ProvisionalInputChange::Dropped(id));
                }
                self.gap(InputGap::logical(lost.packet.sample.producer(), LossReason::MatcherCapacity, oldest.time));
            }
            if let Some(observation) = observation {
                stage(ProvisionalInputChange::Opened(observation));
            }
            let order = Order {
                time: time.recv_t_us,
                qpc: packet.receipt.qpc.0,
                producer: producer.index(),
                source: packet.receipt.sequence,
                part,
            };
            self.slots.insert(order, PendingInput {
                id, admission, time, tick_anchor, packet: Arc::clone(&packet), part, action, monitor, geometry,
                observation: observation.map(|item| item.id), pen_transition,
            });
        }
        Ok(())
    }

    pub fn ready(&mut self, admitted_through: SessionTimeUs) -> Option<InputStep> {
        #[cfg(all(test,feature="dev-log"))]
        {self.probe_wait_reason=None;}
        let bound = self.producer_floor()?.min(admitted_through);
        self.take(Decision::Ready(bound))
    }

    /// Decide records at or below `limit` at a closing boundary (§6.3). Missing
    /// partners are treated as at expiry; records whose windows no producer
    /// progress covers are returned once as `Undecidable`.
    pub fn finish(&mut self, limit: SessionTimeUs) -> Option<InputStep> {
        self.take(Decision::Closing(limit))
    }

    pub fn certified_before(&self) -> Option<SessionTimeUs> {
        self.producer_floor()
    }

    // Snapshot only after ready() has exhausted the current producer prefix.
    // No new correlation pass and no packet payload in diagnostic records.
    #[cfg(all(test,feature="dev-log"))]
    pub(crate) fn probe_head(&self) -> Option<((usize,u64,u8), &'static str)> {
        let k=self.first_item()?;
        let label=match self.slots.get(&k).map(|s|s.action) {
            Some(Action::Key(_))=>"key",
            Some(Action::Button{..})=>"button",
            Some(Action::Wheel{..})=>"wheel",
            Some(Action::Motion(_))=>"motion",
            Some(_)=>"other",
            None=>"boundary",
        };
        Some(((k.producer,k.source.0,k.part),label))
    }

    pub fn invalidate_through(&mut self, through: SessionTimeUs) {
        self.pen.forget_links();
        raise(&mut self.gap_barrier, through);
    }

    /// Every undecided record, the rows decided but not yet taken, and the
    /// gaps not yet taken. The caller accounts the admitted ones.
    pub fn discard(&mut self) -> Discarded {
        #[cfg(feature="dev-log")]
        if self.wheel_counts != [0; 4] {
            let [single, multi, expired, closing] = std::mem::take(&mut self.wheel_counts);
            crate::devlog::devlog!("input",
                "wheel_runs single={single} multi={multi} expired={expired} closing={closing}");
        }
        #[cfg(feature="dev-log")]
        if self.sequence_runs != 0 || self.transition_ticks != [0; 3] {
            let runs = std::mem::take(&mut self.sequence_runs);
            let [equal, unequal, missing] = std::mem::take(&mut self.transition_ticks);
            crate::devlog::devlog!("input",
                "sequence_multi runs={runs} tick_equal={equal} tick_unequal={unequal} tick_missing={missing}");
        }
        self.pen.discard();
        self.removals.clear();
        self.synchronization = None;
        Discarded {
            pending: std::mem::take(&mut self.slots).into_values().collect(),
            decided: std::mem::take(&mut self.decided).into_values().collect(),
            gaps: std::mem::take(&mut self.gaps).into_values().collect(),
        }
    }

    fn producer_floor(&self) -> Option<SessionTimeUs> {
        if self.closed {
            return Some(SessionTimeUs(i64::MAX));
        }
        self.bounds.into_iter().try_fold(SessionTimeUs(i64::MAX), |floor, bound| Some(floor.min(bound?)))
    }

    pub fn unresolved_before(&self) -> Option<SessionTimeUs> {
        let producer = self.producer_floor()?;
        let first = self.first_item().map(|order| order.time);
        [Some(producer), first, self.first_gap().map(|gap| gap.first())].into_iter().flatten().min()
    }

    fn first_gap(&self) -> Option<InputGap> {
        self.gaps.values().copied().min_by_key(InputGap::first)
    }

    fn first_item(&self) -> Option<Order> {
        [self.slots.first_key_value().map(|(order, _)| *order),
            self.decided.first_key_value().map(|(order, _)| *order),
            self.removals.first_key_value().map(|(order, _)| *order),
            self.synchronization.map(|(order, _)| order)].into_iter().flatten().min()
    }

    fn take(&mut self, decision: Decision) -> Option<InputStep> {
        let due = |time: SessionTimeUs| match decision {
            Decision::Ready(bound) => time < bound,
            Decision::Closing(limit) => time <= limit,
        };
        loop {
            let first = self.first_item();
            if let Some(gap) = self.first_gap()
                && first.is_none_or(|order| gap.first() <= order.time)
                && due(gap.first())
            {
                self.gaps.remove(&(gap.producer.index(), gap.reason));
                // An optional HID loss does not interrupt keyboard and pointer continuity.
                if gap.producer != Producer::OptionalHid {
                    self.invalidate_through(gap.last());
                }
                return Some(InputStep::Gap(gap));
            }
            let order = first?;
            if self.synchronization.is_some_and(|(pending, _)| pending == order) {
                if !due(order.time) { return None; }
                let (_, state) = self.synchronization.take()?;
                return Some(InputStep::Synchronize { state, at: order.time });
            }
            if self.removals.contains_key(&order) {
                if !due(order.time) { return None; }
                let id = self.removals.remove(&order)?;
                raise(&mut self.gap_barrier, order.time);
                return Some(InputStep::DeviceRemoved { id, at: order.time });
            }
            // Rows decided while open may lie past a later closing limit; they
            // stay for the caller's discard like any record outside admission.
            let limit = match decision {
                Decision::Closing(limit) if order.time > limit => return None,
                Decision::Closing(limit) => Some(limit),
                Decision::Ready(_) => None,
            };
            if let Some(row) = self.decided.remove(&order) {
                return Some(InputStep::Record(row));
            }
            match self.slots.get(&order)?.action {
                Action::Motion(_) => {
                    if self.transition_wait().is_some_and(|(_,hold)| hold == 0)
                        && let Decision::Ready(bound) = decision
                    {
                        // Hook -> motion -> Raw: decide_pair moved the Raw
                        // transition out of slots. Use the same ordered cut as
                        // decide_motion, without emitting the transition first.
                        #[cfg(test)]
                        let use_decided = !self.reference_mode;
                        #[cfg(not(test))]
                        let use_decided = true;
                        if use_decided && self.decided.range(order..).next()
                            .is_some_and(|(cut,row)| cut.time < bound
                                && cut.time.0.saturating_sub(order.time.0) <= MATCH_WINDOW_US
                                && matches!(row.first.action,Action::Key(_) | Action::Button{..} | Action::Wheel{..}))
                        {
                            #[cfg(test)]
                            if !self.covers(order,MATCH_WINDOW_US,decision) {self.probe_decided_motion+=1;}
                            self.decide_motion(order,limit);
                            continue;
                        }
                        // decide_motion already stops at a transition. The complete
                        // prefix is immutable once every producer has passed it.
                        if self.early_transitions() && self.slots.range(order..)
                            .take_while(|(k,_)| k.time < bound && k.time.0-order.time.0 <= MATCH_WINDOW_US)
                            .find(|(_,s)| !matches!(s.action,Action::Motion(_)))
                            .is_some_and(|(_,s)| matches!(s.action,Action::Key(_) | Action::Button{..} | Action::Wheel{..}))
                        {
                            self.decide_motion(order,limit);
                            continue;
                        }
                        #[cfg(test)]
                        if self.reference_mode && !self.probe_joint {
                            // Only an already certified transition can seal this
                            // two-receipt motion prefix in the experiment.
                            let mut it = self.slots.range(order..).skip(1);
                            if let (Some((&b, second)), Some((&cut, barrier))) = (it.next(), it.next())
                                && cut.time < bound && cut.time.0-order.time.0 <= MATCH_WINDOW_US
                                && matches!(barrier.action, Action::Button { .. } | Action::Key(_))
                                && self.slots[&order].admission == second.admission
                                && compatible(&self.slots[&order], second)
                                && !self.separated(order.time,b.time)
                                && self.decided.range(order..=cut).next().is_none()
                                && self.synchronization.as_ref().is_none_or(|(k,_)| *k > cut)
                                && [order,b].iter().any(|k| matches!(self.slots[k].packet.sample,
                                    InputSample::RawPointer(raw) if raw.device.is_some()))
                            {
                                self.decide_motion(order, limit);
                                continue;
                            }
                        }
                    }
                    if !self.covers(order, MATCH_WINDOW_US, decision) {
                        #[cfg(all(test,feature="dev-log"))]
                        { self.probe_wait_reason=Some(("motion_window",1,order.time.0.saturating_add(MATCH_WINDOW_US))); }
                        return self.undecidable(decision);
                    }
                    self.decide_motion(order, limit);
                }
                Action::Wheel { axis, .. } => {
                    let run = self.wheel_run(order, axis, limit);
                    let last = *run.last().unwrap_or(&order);
                    let expired = self.covers(last, MATCH_WINDOW_US, decision);
                    // Only an open stream can release a certified run early.
                    // Closing retains its original coverage and loss rules.
                    let hold = if !expired && matches!(decision, Decision::Ready(_)) {
                        self.wheel_hold(&run)
                    } else { None };
                    let early = hold.is_some_and(|span| self.covers(last, span, decision));
                    if !expired && !early {
                        #[cfg(all(test,feature="dev-log"))]
                        // Diagnostic control only. Keep the movement boundary and
                        // compound packet parts. Retire only a certified head.
                        if self.probe_skip_wheel_wait && matches!(decision, Decision::Ready(_))
                            && self.covers(order,0,decision)
                        {
                            self.unpaired(order);
                            continue;
                        }
                        #[cfg(all(test,feature="dev-log"))]
                        { self.probe_wait_reason=Some({
                            let last=last.time.0;
                            if hold == Some(0) {("pair_floor",run.len(),last)}
                            else {("wheel_window",run.len(),last.saturating_add(MATCH_WINDOW_US))}
                        }); }
                        return self.undecidable(decision);
                    }
                    #[cfg(feature="dev-log")]
                    {
                        let bucket = match decision {
                            Decision::Closing(_) => 3,
                            Decision::Ready(_) if expired => 2,
                            Decision::Ready(_) => usize::from(run.len() > 2),
                        };
                        self.wheel_counts[bucket] += 1;
                    }
                    self.decide_wheel(run);
                }
                _ => {
                    if let Decision::Ready(bound) = decision
                        && self.sequence_head(order, bound) {
                        continue;
                    }
                    let members = self.component(order, limit);
                    if let Some((radius,hold)) = self.transition_wait()
                        && matches!(decision, Decision::Ready(_))
                        && matches!(self.slots[&order].action, Action::Key(_) | Action::Button { .. })
                    {
                        // Test C: release a lone Raw transition at the supplied
                        // publication boundary. Leave hook-only handling intact.
                        #[cfg(test)]
                        if self.probe_raw_release && members.len() == 1 && raw_side(order)
                            && self.covers(order, 0, decision)
                        {
                            self.unpaired(order);
                            continue;
                        }
                        let last = *members.last().unwrap();
                        let unique = members.len() == 2 && members.iter().all(|k|
                            !self.pair_gap(k.time,last.time) && promoted_tip(&self.slots[k]).is_none())
                            && if raw_side(order) { !self.crosses_pair(order,last) }
                               else { !self.crosses_pair(last,order) };
                        if !self.covers(last, if unique { hold } else { radius }, decision) {
                            #[cfg(all(test,feature="dev-log"))]
                            { self.probe_wait_reason=Some({
                                let tag=if unique {"pair_floor"} else {match members.len() {
                                    1=>"single_window",2=>"guard_window",_=>"rival_window",
                                }};
                                (tag,members.len(),last.time.0.saturating_add(if unique {hold}else{radius}))
                            }); }
                            return None;
                        }
                        self.decide(members);
                        continue;
                    }
                    if !self.covers(*members.last().unwrap_or(&order), MATCH_WINDOW_US, decision) {
                        #[cfg(all(test,feature="dev-log"))]
                        { self.probe_wait_reason=Some(("window",members.len(),members.last().unwrap_or(&order).time.0.saturating_add(MATCH_WINDOW_US))); }
                        return self.undecidable(decision);
                    }
                    self.decide(members);
                }
            }
        }
    }

    /// Every receipt up to `span_us` past `last` (capped at a closing limit) is known.
    fn covers(&self, last: Order, span_us: i64, decision: Decision) -> bool {
        let through = SessionTimeUs(last.time.0.saturating_add(span_us));
        match decision {
            Decision::Ready(bound) => through < bound,
            Decision::Closing(limit) => self.producer_floor().is_some_and(|floor| through.min(limit) < floor),
        }
    }

    /// While open, an undecided record waits. At a closing boundary the first
    /// undecidable record makes every later admitted record undecidable too,
    /// because the required coverage only grows with receipt time.
    fn undecidable(&mut self, decision: Decision) -> Option<InputStep> {
        let Decision::Closing(limit) = decision else { return None };
        let stalled: Vec<_> = self.slots.range(..lower_order(SessionTimeUs(limit.0.saturating_add(1))))
            .map(|(order, _)| *order).collect();
        // The missing range starts at the last progress that every producer delivered.
        let first = stalled.first().map(|order| order.time).unwrap_or(limit);
        let since = self.producer_floor().map_or(first, |floor| floor.min(first));
        let records = stalled.into_iter().filter_map(|order| self.take_slot(order)).collect();
        Some(InputStep::Undecidable { records, since })
    }

    fn take_slot(&mut self, order: Order) -> Option<PendingInput> {
        self.pen.retire(&order);
        self.slots.remove(&order)
    }

    /// The connected component of the raw/hook compatibility graph that
    /// contains `start`. A closing boundary excludes records past its limit.
    fn component(&self, start: Order, limit: Option<SessionTimeUs>) -> BTreeSet<Order> {
        let mut members = BTreeSet::from([start]);
        let mut queue = vec![start];
        while let Some(node) = queue.pop() {
            for other in self.candidates(node) {
                if limit.is_none_or(|limit| other.time <= limit) && members.insert(other) {
                    queue.push(other);
                }
            }
        }
        members
    }

    /// Form the rows of one decided key or button component. Edges only
    /// join raw and hook records, so a component without one side is a single record.
    fn decide(&mut self, members: BTreeSet<Order>) {
        let (raws, hooks): (Vec<Order>, Vec<Order>) = members.iter().partition(|order| raw_side(**order));
        match (raws.as_slice(), hooks.as_slice()) {
            (&[raw], &[hook]) if !self.crosses_pair(raw, hook) => {
                let end = raw.time.max(hook.time);
                let discontinuous = self.pair_gap(raw.time, end) || self.pair_gap(hook.time, end);
                let correlation = if discontinuous {
                    Correlation::Discontinuous
                } else {
                    match (self.slots[&raw].action, self.slots[&hook].action) {
                        (Action::Key(a), Action::Key(b)) if a.virtual_key != VK_PACKET && (a.scan.is_none() || b.scan.is_none()) =>
                            Correlation::MissingScan,
                        _ => Correlation::Matched,
                    }
                };
                self.decide_pair(raw, hook, correlation, true);
            }
            ([], _) | (_, []) => {
                for order in members {
                    self.unpaired(order);
                }
            }
            _ => {
                let injected = hooks.iter().all(|hook| injected_hook(&self.slots[hook].packet.sample))
                    && raws.iter().all(|raw| null_handle(&self.slots[raw].packet.sample));
                let (raw_count, hook_count) = (len_u32(&raws), len_u32(&hooks));
                let mut absorbed: Vec<_> = hooks.iter().filter_map(|hook| {
                    self.pen.take_link(hook);
                    self.take_slot(*hook)
                }).collect();
                for (index, raw) in raws.into_iter().enumerate() {
                    self.pen.take_link(&raw);
                    let Some(first) = self.take_slot(raw) else { continue };
                    let lead = index == 0;
                    self.decided.insert(raw, CorrelatedInput {
                        first, partners: Vec::new(), correlation: Correlation::Ambiguous, promotion: None,
                        cluster: Some(Cluster {
                            raw: raw_count, hooks: hook_count, injected,
                            excess_hooks: if lead { hook_count.saturating_sub(raw_count) } else { 0 },
                        }),
                        absorbed: if lead { std::mem::take(&mut absorbed) } else { Vec::new() },
                    });
                }
            }
        }
    }

    /// The reporting provider owns both receipt and merge order. The other
    /// receipt remains available for approval, position and tick evidence.
    fn decide_pair(&mut self, raw: Order, hook: Order, correlation: Correlation, promote: bool) {
        let (first, other) = if matches!(self.slots[&hook].action, Action::Motion(_)) {
            (hook, raw)
        } else { (raw, hook) };
        let promotion = if promote { self.promotion(&[first, other], correlation) } else { None };
        let (Some(first_input), Some(partner)) = (self.take_slot(first), self.take_slot(other)) else { return };
        // Observe the completed decision. Neither a missing tick nor a
        // disagreement changes origin, position, order or delivery time.
        #[cfg(feature="dev-log")]
        if correlation == Correlation::Matched
            && matches!(first_input.action, Action::Key(_) | Action::Button { .. }) {
            let bucket = match (first_input.packet.receipt.message_tick_ms, partner.packet.receipt.message_tick_ms) {
                (Some(a), Some(b)) => usize::from(a != b),
                _ => 2,
            };
            self.transition_ticks[bucket] += 1;
        }
        self.decided.insert(first, CorrelatedInput {
            first: first_input, partners: vec![partner], correlation, promotion, cluster: None, absorbed: Vec::new(),
        });
    }

    /// A record without a partner becomes its own row. A hook record here is
    /// in the hook-only state (stage I3).
    fn unpaired(&mut self, order: Order) {
        let correlation = if self.crosses_gap(order.time) { Correlation::Discontinuous } else { Correlation::Unmatched };
        let promotion = self.promotion(&[order], correlation);
        let Some(first) = self.take_slot(order) else { return };
        self.decided.insert(order, CorrelatedInput {
            first, partners: Vec::new(), correlation, promotion, cluster: None, absorbed: Vec::new(),
        });
    }

    /// D-7 B. Decide only the covered prefix, never collect past a transition.
    /// Two dense providers use the same ordinal rule as a wheel run. Leave
    /// uncertain packets independent so the normal privacy and health paths
    /// process each at its own receipt.
    fn decide_motion(&mut self, start: Order, limit: Option<SessionTimeUs>) {
        let end = SessionTimeUs(start.time.0.saturating_add(MATCH_WINDOW_US));
        let admission = self.slots[&start].admission;
        let mut raws = Vec::new();
        let mut hooks: Vec<Order> = Vec::new();
        let mut following = None;
        let barrier = self.decided.range(start..).next().map(|(key, _)| *key)
            .into_iter().chain(self.synchronization.as_ref().map(|(key, _)| *key)).min();
        // Keep equal-QPC Raw Input packets together. Never start the next
        // batch to make the counts balance. The hook run can arrive first.
        for (&key, slot) in self.slots.range(start..) {
            if key.time > end || limit.is_some_and(|t| key.time > t)
                || barrier.is_some_and(|b| key >= b) || slot.admission != admission
                || !matches!(slot.action, Action::Motion(_))
                || (key != start && self.separated(start.time, key.time)) {
                break;
            }
            if raw_side(key) {
                if raws.first().is_some_and(|r: &Order| r.qpc != key.qpc) {
                    #[cfg(test)]
                    if self.probe_relative_run && raw_side(start) && hooks.is_empty()
                        && matches!(slot.action, Action::Motion(Motion::Relative { .. }))
                    {
                        raws.push(key);
                        continue;
                    }
                    following = Some(key);
                    break;
                }
                raws.push(key);
            } else {
                if !raws.is_empty() && (!raw_side(start) || hooks.len() >= raws.len()) {
                    following = Some(key);
                    break;
                }
                hooks.push(key);
            }
        }
        #[cfg(test)]
        if (self.probe_individual_expiry && raws.is_empty())
            || (self.probe_relative_run && hooks.len() != 1
                && raws.windows(2).any(|p| p[0].qpc != p[1].qpc))
        {
            // Expire only the head. Never turn separate reads into a FIFO batch.
            self.unpaired(start);
            return;
        }
        let device = |key: &Order| match self.slots[key].packet.sample {
            InputSample::RawPointer(raw) => raw.device,
            _ => None,
        };
        // A retrieved head followed by buffered motion from the same
        // cycle competes for the lone leading hook. Veto only, no lookahead
        // outside the already covered prefix, no reassignment of the head.
        #[cfg(test)]
        if let ([raw], [hook], Some(next)) = (raws.as_slice(), hooks.as_slice(), following)
            && *hook == start && raw_side(next)
            && let Some(id) = self.probe_cycles.get(&raw.source)
            && self.probe_cycles.get(&next.source) == Some(id)
            && device(raw).is_some() && device(raw) == device(&next)
            && compatible(&self.slots[&next], &self.slots[hook])
        {
            self.unpaired(*hook);
            self.unpaired(*raw);
            return;
        }
        // A missing event must not shift all subsequent pairs by one.
        // A competing neighbour can veto a pair, never establish one.
        if let ([raw], [hook], Some(next)) = (raws.as_slice(), hooks.as_slice(), following)
            && raw_side(next) == raw_side(start)
            && next.qpc.abs_diff(raw.qpc.max(hook.qpc)) <= raw.qpc.abs_diff(hook.qpc)
        {
            self.unpaired(start);
            return;
        }
        let single = raws.first().is_some_and(|first| device(first).is_some()
            && raws.iter().all(|raw| device(raw) == device(first)));
        if single && raws.len() == hooks.len() && raws.iter().zip(&hooks)
            .all(|(r,h)| compatible(&self.slots[r], &self.slots[h])) {
            for (raw, hook) in raws.into_iter().zip(hooks) {
                self.decide_pair(raw, hook, Correlation::Matched, false);
            }
            return;
        }
        // Only a single retrieved batch of relative packets may be summed.
        if single && raw_side(start) && let [hook] = hooks.as_slice() && raws.len() > 1
            && raws.iter().all(|r| matches!(self.slots[r].action, Action::Motion(Motion::Relative { .. }))
                && compatible(&self.slots[r], &self.slots[hook])) {
            let first = self.take_slot(*hook).expect("pending motion hook");
            let partners = raws.into_iter().filter_map(|r| self.take_slot(r)).collect();
            self.decided.insert(*hook, CorrelatedInput { first, partners, correlation: Correlation::Matched,
                promotion: None, cluster: None, absorbed: Vec::new() });
            return;
        }
        let ambiguous = !raws.is_empty() && !hooks.is_empty();
        for key in raws.into_iter().chain(hooks) {
            self.unpaired(key);
            if ambiguous && let Some(row) = self.decided.get_mut(&key)
                && row.correlation == Correlation::Unmatched {
                row.correlation = Correlation::Ambiguous;
            }
        }
    }

    // None retains the full window. Zero still requires strict progress
    // and admission beyond the last receipt of the entire selected run.
    fn wheel_hold(&self, run: &[Order]) -> Option<i64> {
        #[cfg(test)]
        if self.reference_mode {
            let (_, hold) = self.probe_wait?;
            return (run.len() == 2 && compatible(&self.slots[&run[0]], &self.slots[&run[1]]))
                .then_some(hold);
        }
        #[cfg(test)]
        if run.len() > self.probe_wheel_limit { return None; }
        self.wheel_compatible(run).then_some(0)
    }

    // Never trim a known unmatched tail to force a balance.
    // wheel_run already enforces axis, admission, continuity and the run cap.
    fn wheel_compatible(&self,run:&[Order])->bool {
        if run.is_empty() || run.len()%2!=0 {return false;}
        let mut hooks=run.iter().copied().filter(|k|!raw_side(*k));
        let mut device=None;
        for raw in run.iter().copied().filter(|k|raw_side(*k)) {
            let Some(hook)=hooks.next() else {return false};
            let InputSample::RawPointer(p)=self.slots[&raw].packet.sample else {return false};
            if p.device.is_none() || (device.is_some() && p.device!=device)
                || raw.time.0.abs_diff(hook.time.0)>MATCH_WINDOW_US as u64
                || !compatible(&self.slots[&raw],&self.slots[&hook])
                || self.crosses_gap(raw.time) || self.crosses_gap(hook.time) {return false;}
            device=p.device;
        }
        device.is_some() && hooks.next().is_none()
    }

    /// The maximal run of same-axis wheel records from both producers that
    /// starts at `start`: consecutive members are within the match window, in
    /// the same admission epoch and continuity interval (stage I2).
    fn wheel_run(&self, start: Order, axis: WheelAxis, limit: Option<SessionTimeUs>) -> Vec<Order> {
        let admission = self.slots[&start].admission;
        let mut run = vec![start];
        for (order, input) in self.slots.range(start..).skip(1) {
            let last = run[run.len() - 1];
            if order.time.0.saturating_sub(last.time.0) > MATCH_WINDOW_US || limit.is_some_and(|limit| order.time > limit)
                || run.len() == MAX_WHEEL_RUN
            {
                break;
            }
            if matches!(input.action, Action::Wheel { axis: other, .. } if other == axis)
                && input.admission == admission && !self.separated(last.time, order.time)
            {
                run.push(*order);
            }
        }
        if run.len() == MAX_WHEEL_RUN {
            // A capped run is cut only where its raw and hook counts are equal,
            // so no ordinal pair spans the cut; otherwise it is decided whole.
            let mut balance = 0_i64;
            let cut = run.iter().enumerate().filter_map(|(index, order)| {
                balance += if raw_side(*order) { 1 } else { -1 };
                (balance == 0).then_some(index + 1)
            }).last();
            if let Some(cut) = cut {
                run.truncate(cut);
            }
        }
        run
    }

    /// One device's raw records and the hook records of a run pair by
    /// ordinal when their counts are equal. Otherwise every hook record is a
    /// row with unavailable raw values and the raw records are consumed by
    /// the run's first row. A run with one producer only stays unpaired.
    fn decide_wheel(&mut self, run: Vec<Order>) {
        let (raws, hooks): (Vec<Order>, Vec<Order>) = run.iter().partition(|order| raw_side(**order));
        if raws.is_empty() || hooks.is_empty() {
            for order in run {
                self.unpaired(order);
            }
            return;
        }
        let device = |order: &Order| match self.slots[order].packet.sample {
            InputSample::RawPointer(pointer) => pointer.device,
            _ => None,
        };
        if raws.len() == hooks.len() && raws.iter().all(|raw| device(raw) == device(&raws[0])) {
            for (raw, hook) in raws.into_iter().zip(hooks) {
                self.decide_pair(raw, hook, Correlation::Matched, false);
            }
            return;
        }
        let cluster = Cluster { raw: len_u32(&raws), hooks: len_u32(&hooks), injected: false, excess_hooks: 0 };
        let mut absorbed: Vec<_> = raws.into_iter().filter_map(|raw| self.take_slot(raw)).collect();
        for hook in hooks {
            let Some(first) = self.take_slot(hook) else { continue };
            self.decided.insert(hook, CorrelatedInput {
                first, partners: Vec::new(), correlation: Correlation::Ambiguous, promotion: None, cluster: Some(cluster),
                absorbed: std::mem::take(&mut absorbed),
            });
        }
    }

    /// Another raw/hook pair of the same order class whose raw order and hook
    /// order disagree with this pair's. The crossing makes only this
    /// component ambiguous; it is not propagated to other records.
    fn crosses_pair(&self, raw: Order, hook: Order) -> bool {
        let action = self.slots[&raw].action;
        self.slots.range(window(hook.time)).any(|(other_raw, candidate)| {
            #[cfg(test)]
            if self.probe_wait.is_some_and(|(r,_)| other_raw.time.0.abs_diff(hook.time.0) > r as u64) {
                return false;
            }
            other_raw.producer == raw.producer && *other_raw != raw && same_order_class(candidate.action, action)
                && self.candidates(*other_raw).any(|other_hook| other_hook != hook && other_raw.cmp(&raw) != other_hook.cmp(&hook))
        })
    }

    /// A promotion link exists only for a certain association.
    fn promotion(&mut self, records: &[Order], correlation: Correlation) -> Option<PenPromotion> {
        if !matches!(correlation, Correlation::Matched | Correlation::Unmatched) {
            for record in records {
                self.pen.take_link(record);
            }
            return None;
        }
        records.iter().find_map(|slot| self.pen.take_link(slot).or_else(|| self.link_pen(*slot)))
    }

    fn link_pen(&mut self, order: Order) -> Option<PenPromotion> {
        let endpoint = &self.slots[&order];
        let (direction, is_pen) = match (endpoint.pen_transition, promoted_tip(endpoint)) {
            (Some(down), _) => (down, true),
            (None, Some(down)) => (down, false),
            _ => return None,
        };
        let peers: Vec<_> = self.pen_peers(order, direction, is_pen).collect();
        let &[peer] = peers.as_slice() else {
            self.pen.mark_ambiguous(peers);
            return None;
        };
        let reciprocal: Vec<_> = self.pen_peers(peer, direction, !is_pen).collect();
        if reciprocal.as_slice() != [order] {
            // A retired alternative must never turn a rival's later
            // lookup into a falsely unique association.
            self.pen.mark_ambiguous(std::iter::once(peer).chain(reciprocal));
            return None;
        }
        if self.pen.is_ambiguous(&order) || self.pen.is_ambiguous(&peer) {
            self.pen.mark_ambiguous([peer]);
            return None;
        }
        let (pen, pointer) = if is_pen { (order, peer) } else { (peer, order) };
        // If the hook itself cannot be independently normalized, it cannot
        // make a certain cross-provider association.
        let raw_partners = self.certain_raw_partners(pointer)?;
        let pen_packet = &self.slots[&pen].packet;
        let InputSample::Hid(report) = &pen_packet.sample else { return None };
        let InputSample::HookPointer(hook) = self.slots[&pointer].packet.sample else { return None };
        if self.pen.uncertain_near(report.device, pen.time) || raw_partners.iter().any(|peer| {
            let raw_packet = &self.slots[peer].packet;
            raw_packet.foreground_at_receipt != pen_packet.foreground_at_receipt
                || matches!(raw_packet.sample, InputSample::RawPointer(raw)
                    if promoted(u64::from(raw.extra_information))
                        && raw.extra_information as u8 != hook.extra_information as u8)
        }) {
            return None;
        }
        let link = PenPromotion {
            pen: Arc::clone(&self.slots[&pen].packet),
            pointer: Arc::clone(&self.slots[&pointer].packet),
            gap_us: pointer.time.0.saturating_sub(pen.time.0),
        };
        self.pen.link(peer, link.clone());
        Some(link)
    }

    /// The raw partners of a hook whose own component is a clean pair or has
    /// no raw record at all. Anything else is not a certain association.
    fn certain_raw_partners(&self, hook: Order) -> Option<Vec<Order>> {
        if self.crosses_gap(hook.time) {
            return None;
        }
        let members = self.component(hook, None);
        let raws: Vec<_> = members.iter().copied().filter(|order| raw_side(*order)).collect();
        let hooks = members.len() - raws.len();
        match raws.as_slice() {
            [] => Some(raws),
            &[raw] if hooks == 1 && !self.crosses_gap(raw.time) && !self.crosses_pair(raw, hook) => Some(raws),
            _ => None,
        }
    }

    fn pen_peers(&self, order: Order, down: bool, seek_pointer: bool) -> impl Iterator<Item = Order> + '_ {
        self.slots.range(window(order.time)).filter_map(move |(key, candidate)| {
            let matches = if seek_pointer {
                promoted_tip(candidate)
            } else {
                candidate.pen_transition
            };
            (matches == Some(down) && candidate.admission == self.slots[&order].admission
                && !self.crosses_gap(key.time)).then_some(*key)
        })
    }

    /// Compatible records within the window, in the same admission epoch and
    /// continuity interval.
    fn candidates(&self, order: Order) -> impl Iterator<Item = Order> + '_ {
        let input = &self.slots[&order];
        self.slots.range(window(order.time)).filter_map(move |(key, other)| {
            #[cfg(test)]
            if matches!(input.action, Action::Key(_) | Action::Button { .. })
                && self.probe_wait.is_some_and(|(r,_)| order.time.0.abs_diff(key.time.0) > r as u64)
            {
                return None;
            }
            (input.admission == other.admission && compatible(input, other)
                && !self.separated(order.time, key.time)).then_some(*key)
        })
    }

    /// A recorded gap, barrier or device removal lies between the two receipts,
    /// so they belong to different continuity intervals.
    fn separated(&self, left: SessionTimeUs, right: SessionTimeUs) -> bool {
        let (low, high) = (left.min(right), left.max(right));
        self.gap_barrier.is_some_and(|barrier| low <= barrier && barrier < high)
            || self.continuity_gaps().any(|gap| gap.first() <= high && low <= gap.last())
            || self.removals.range(lower_order(low)..lower_order(SessionTimeUs(high.0.saturating_add(1)))).next().is_some()
    }

    /// Pending gaps that end keyboard and pointer continuity intervals.
    fn continuity_gaps(&self) -> impl Iterator<Item = &InputGap> {
        self.gaps.values().filter(|gap| gap.producer != Producer::OptionalHid)
    }

    /// The candidate window of this receipt crosses a recorded gap, barrier or removal.
    fn crosses_gap(&self, time: SessionTimeUs) -> bool {
        self.gap_through(time, time.0.saturating_add(MATCH_WINDOW_US))
    }

    // A removal after both receipts is a separate ordered event.
    // Transport gaps still guard the full candidate window.
    fn pair_gap(&self, time: SessionTimeUs, end: SessionTimeUs) -> bool {
        if !self.early_transitions() { return self.crosses_gap(time); }
        self.gap_through(time, end.0)
    }

    fn gap_through(&self, time: SessionTimeUs, removal_end: i64) -> bool {
        let lower = time.0.saturating_sub(MATCH_WINDOW_US);
        let upper = time.0.saturating_add(MATCH_WINDOW_US);
        self.gap_barrier.is_some_and(|last| lower <= last.0)
            || self.continuity_gaps().any(|gap| upper >= gap.first().0 && lower <= gap.last().0)
            || self.removals.range(lower_order(SessionTimeUs(lower))..lower_order(SessionTimeUs(removal_end.saturating_add(1))))
                .next().is_some()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct InputIdExhausted;

pub(crate) enum ProvisionalInputChange {
    Opened(ProvisionalInputObservation),
    Dropped(ObservationId),
}

fn promoted_tip(input: &PendingInput) -> Option<bool> {
    let InputSample::HookPointer(hook) = input.packet.sample else { return None };
    if !promoted(hook.extra_information) || hook.extra_information & u64::from(PROMOTED_TOUCH) != 0 {
        return None;
    }
    match input.action {
        Action::Button { logical: Button::Left, down, .. } => Some(down),
        _ => None,
    }
}

/// `LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED`.
const LLKHF_INJECTED_ANY: u32 = 0x12;
/// `LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED`.
const LLMHF_INJECTED_ANY: u32 = 3;

/// A hook record the system flags as injected, at any integrity level.
pub(crate) fn injected_hook(sample: &InputSample) -> bool {
    match sample {
        InputSample::HookKey(key) => key.flags & LLKHF_INJECTED_ANY != 0,
        InputSample::HookPointer(pointer) => pointer.flags & LLMHF_INJECTED_ANY != 0,
        _ => false,
    }
}

fn null_handle(sample: &InputSample) -> bool {
    match sample {
        InputSample::RawKey(key) => key.device.is_none(),
        InputSample::RawPointer(pointer) => pointer.device.is_none(),
        _ => false,
    }
}

fn lower_order(time: SessionTimeUs) -> Order {
    Order { time, qpc: i64::MIN, producer: 0, source: SourceSequence(0), part: 0 }
}

/// Every order whose receipt lies within the match window of `time`.
fn window(time: SessionTimeUs) -> std::ops::Range<Order> {
    lower_order(SessionTimeUs(time.0.saturating_sub(MATCH_WINDOW_US)))
        ..lower_order(SessionTimeUs(time.0.saturating_add(MATCH_WINDOW_US).saturating_add(1)))
}

fn len_u32<T>(items: &[T]) -> u32 {
    u32::try_from(items.len()).unwrap_or(u32::MAX)
}

fn distinct_producers(first: &PendingInput, other: &PendingInput) -> bool {
    matches!(
        (first.packet.sample.producer(), other.packet.sample.producer()),
        (Producer::RawInput, Producer::KeyboardHook | Producer::PointerHook)
            | (Producer::KeyboardHook | Producer::PointerHook, Producer::RawInput)
    )
}

fn compatible(first: &PendingInput, other: &PendingInput) -> bool {
    if !distinct_producers(first, other) {
        return false;
    }
    match (&first.packet.sample, &other.packet.sample) {
        (InputSample::RawKey(raw), InputSample::HookKey(hook)) | (InputSample::HookKey(hook), InputSample::RawKey(raw))
            if raw.virtual_key == VK_PACKET || hook.virtual_key == u32::from(VK_PACKET) =>
        {
            // A packet code unit is not a physical scan code. Match only
            // positively injected evidence with an identical native packet.
            return raw.virtual_key == VK_PACKET && hook.virtual_key == u32::from(VK_PACKET)
                && raw.device.is_none() && hook.flags & LLKHF_INJECTED_ANY != 0
                && u32::from(raw.make_code) == hook.scan_code && (raw.flags & RI_KEY_BREAK != 0) == (hook.flags & LLKHF_UP != 0);
        }
        // An injected hook pairs only with a NULL-handle raw record of the same
        // kind and identity (INP-7, stage I3).
        _ if (unqualified(&first.packet.sample) || unqualified(&other.packet.sample))
            && !(null_handle(&first.packet.sample) || null_handle(&other.packet.sample)) => return false,
        _ => {}
    }
    match (first.action, other.action) {
        (Action::Key(left), Action::Key(right)) => left.compatible(right),
        (Action::Button { logical: left, down: a, .. }, Action::Button { logical: right, down: b, .. }) => {
            left == right && a == b
        }
        (Action::Wheel { axis: a, value: left }, Action::Wheel { axis: b, value: right }) => a == b && left == right,
        (Action::Motion(_), Action::Motion(_)) => true,
        _ => false,
    }
}

fn unqualified(sample: &InputSample) -> bool {
    match sample {
        InputSample::HookKey(key) => key.flags & LLKHF_INJECTED_ANY != 0 || key.virtual_key == u32::from(VK_PACKET),
        InputSample::HookPointer(pointer) => pointer.flags & LLMHF_INJECTED_ANY != 0 && !promoted(pointer.extra_information),
        _ => false,
    }
}

fn same_order_class(a: Action, b: Action) -> bool {
    matches!((a, b),
        (Action::Key(_), Action::Key(_))
        | (Action::Button { .. } | Action::Wheel { .. }, Action::Button { .. } | Action::Wheel { .. }))
}

impl InputMatcher {
    // SequenceMulti works only at the FIFO head. Validate the entire pending
    // family before consuming any slot. A refusal leaves Multi in charge.
    fn sequence_head(&mut self, head: Order, bound: SessionTimeUs) -> bool {
        #[cfg(test)]
        if self.multi_only { return false; }
        let first = &self.slots[&head];
        let keys = match first.action {
            Action::Key(_) => true,
            Action::Button { .. } => false,
            _ => return false,
        };
        if head.time >= bound || self.synchronization.is_some() || !self.removals.is_empty()
            || self.first_gap().is_some() || self.crosses_gap(head.time) {
            return false;
        }
        let mut raw = Vec::new();
        let mut hooks = Vec::new();
        let mut device = None;
        for (&order, slot) in &self.slots {
            match slot.action {
                Action::Key(k) if keys => {
                    if k.scan.is_none() || k.virtual_key == VK_PACKET { return false; }
                }
                Action::Button { .. } if !keys => {}
                Action::Wheel { .. } if !keys => return false,
                Action::AltGrCompanion if keys => return false,
                _ => continue,
            }
            // Never ignore an already queued but uncertified competitor.
            if order.time >= bound || slot.admission != first.admission { return false; }
            let id = match slot.packet.sample {
                InputSample::RawKey(k) => k.device,
                InputSample::RawPointer(p) if !promoted(u64::from(p.extra_information)) => p.device,
                InputSample::HookPointer(p) if promoted(p.extra_information) => return false,
                InputSample::HookKey(_) | InputSample::HookPointer(_) => {
                    if injected_hook(&slot.packet.sample) { return false; }
                    hooks.push(order);
                    continue;
                }
                _ => return false,
            };
            if id.is_none() || device.is_some() && device != id { return false; }
            device = id;
            raw.push(order);
        }

        if raw.is_empty() || hooks.is_empty() {
            // Keep the original premature split only as a regression control.
            #[cfg(all(test,feature="dev-log"))]
            if self.probe_split_singletons {
                for order in raw.into_iter().chain(hooks) { self.unpaired(order); }
                self.sequence_runs += 1;
                return true;
            }
            return false;
        }
        if raw.len() == hooks.len() {
            // Validate the entire sequence before consuming even its first pair.
            if !raw.iter().zip(&hooks).all(|(r,h)| compatible(&self.slots[r], &self.slots[h])) {
                return false;
            }
            for (r,h) in raw.into_iter().zip(hooks) {
                self.decide_pair(r,h,Correlation::Matched,true);
            }
        } else {
            // A repeated edge with a missing copy has no reliable ordinal.
            // Reuse the ambiguity and absorbed-hook accounting of decide().
            if !raw.iter().all(|r| compatible(&self.slots[r], &self.slots[&hooks[0]]))
                || !hooks.iter().all(|h| compatible(&self.slots[&raw[0]], &self.slots[h])) {
                return false;
            }
            self.decide(raw.into_iter().chain(hooks).collect());
        }
        #[cfg(feature="dev-log")]
        { self.sequence_runs += 1; }
        true
    }
}

#[cfg(all(test, feature = "dev-log"))]
impl InputMatcher {
    // Separate decides behind a blocked head. Timeline uses the same probe
    // on a restricted prefix. Neither publishes or observes held state here.
    pub(crate) fn probe_origin_pairs(&mut self, admission: SessionTimeUs) {
        let Some(floor) = self.producer_floor() else { return };
        let bound = floor.min(admission);
        let mut after: Option<Order> = None;
        loop {
            let from = after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
            let Some((&raw, _)) = self.slots.range((from, std::ops::Bound::Unbounded))
                .take_while(|(k, _)| k.time < bound)
                .find(|(k, s)| raw_side(**k) && matches!(s.action, Action::Key(_) | Action::Button { .. }))
            else { break };
            after = Some(raw);
            // Include even a known competitor beyond the current floor (§13.3).
            let members = self.component(raw, None);
            if members.len() != 2 { continue; }
            let last = *members.last().unwrap();
            let hook = *members.iter().find(|k| !raw_side(**k)).unwrap();
            if self.covers(last, 0, Decision::Ready(bound))
                && members.iter().all(|k| !self.pair_gap(k.time, last.time)
                    && promoted_tip(&self.slots[k]).is_none())
                && !self.crosses_pair(raw, hook)
            {
                self.decide(members);
            }
        }
    }

    // Reference replay for small synthetic traces only. Hide later buckets
    // from both candidates() and crosses_pair(), without changing either.
    // split_off/append are test scaffolding, not a proposed hot path.
    pub(crate) fn probe_origin_timeline(&mut self, previous: SessionTimeUs, admission: SessionTimeUs) {
        let Some(floor) = self.producer_floor() else { return };
        let bound = floor.min(admission);
        if previous >= bound { return; }
        let times: BTreeSet<_> = self.slots.range(lower_order(previous)..lower_order(bound))
            .filter(|(_, s)| matches!(s.action, Action::Key(_) | Action::Button { .. }))
            .map(|(k, _)| k.time).collect();
        for time in times {
            // The complete microsecond is strictly below the real bound.
            let before = SessionTimeUs(time.0 + 1);
            let mut later = self.slots.split_off(&lower_order(before));
            self.probe_origin_pairs(before);
            self.slots.append(&mut later);
        }
    }

    pub(crate) fn probe_origin_decided(&self) -> impl Iterator<Item = u64> + '_ {
        self.decided.values().map(|r| r.first.packet.receipt.sequence.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support::{collected, hook_key, raw_key, time}, *};

    /// The A key: VK 0x41, scan 0x1e.
    const A: u16 = 0x41;

    fn push(matcher: &mut InputMatcher, sample: InputSample, at: i64) -> Vec<ProvisionalInputChange> {
        let mut changes = Vec::new();
        matcher.push(
            collected(sample, at, None), AdmissionEpoch(1), time(at), None, |_| None,
            |_| (Evidence::Unavailable(UnavailableReason::NotObserved), Evidence::Unavailable(UnavailableReason::NotObserved)),
            (Evidence::Unavailable(UnavailableReason::NotObserved), Evidence::Unavailable(UnavailableReason::NotObserved)),
            |change| changes.push(change),
        ).expect("an id");
        changes
    }

    fn raw(at: i64) -> (InputSample, i64) { (raw_key(A, 0x1e, 0), at) }
    fn hook(at: i64) -> (InputSample, i64) { (hook_key(u32::from(A), 0x1e, 0), at) }

    fn matcher(records: impl IntoIterator<Item = (InputSample, i64)>) -> InputMatcher {
        let mut matcher = InputMatcher::new();
        for (sample, at) in records {
            push(&mut matcher, sample, at);
        }
        matcher
    }

    fn progress(matcher: &mut InputMatcher, before: i64) {
        for producer in Producer::ALL {
            matcher.progress(producer, SessionTimeUs(before));
        }
    }

    fn steps(matcher: &mut InputMatcher, through: i64) -> Vec<InputStep> {
        progress(matcher, through);
        std::iter::from_fn(|| matcher.ready(SessionTimeUs(through))).collect()
    }

    /// The correlation and record count of each row, `None` for other steps.
    fn rows(steps: &[InputStep]) -> Vec<Option<(Correlation, usize)>> {
        steps.iter().map(|step| match step {
            InputStep::Record(row) => Some((row.correlation, row.slots().count())),
            _ => None,
        }).collect()
    }

    #[cfg(feature="dev-log")]
    #[test]
    fn r17_joint_origin_sequence_scope() {
        let mut other = raw(3_000);
        if let InputSample::RawKey(k) = &mut other.0 { k.device=Some(DeviceId(2)); }
        let mut devices=matcher([raw(1_000),hook(1_100),other,hook(3_100)]);
        assert_eq!(rows(&steps(&mut devices,100_000)),[Some((Correlation::Ambiguous,1));2]);
        assert_eq!(devices.sequence_runs,0);

        let mut gapped=matcher([raw(1_000),hook(5_000)]);
        gapped.gap(InputGap::logical(Producer::KeyboardHook,LossReason::NativeQueueOverflow,SessionTimeUs(3_000)));
        assert_eq!(rows(&steps(&mut gapped,100_000)),
            [Some((Correlation::Discontinuous,1)),None,Some((Correlation::Discontinuous,1))]);
        assert_eq!(gapped.sequence_runs,0);

        // Same control, reversed edges. Falling back must preserve the
        // existing ordering checks. A partial zip must consume nothing.
        let crossed = || matcher([raw(1_000),(hook_key(u32::from(A),0x1e,0x80),1_100),
            (raw_key(A,0x1e,1),2_000),hook(2_100)]);
        let mut seq=crossed();
        let mut baseline=crossed();
        baseline.multi_only=true;
        assert_eq!(rows(&steps(&mut seq,100_000)), rows(&steps(&mut baseline,100_000)));

        let mut closing=matcher([raw(1_000)]);
        assert!(matches!(closing.finish(SessionTimeUs(1_000)),Some(InputStep::Undecidable {..})));
        assert_eq!(closing.sequence_runs,0);
    }

    #[test]
    fn only_hook_motion_opens_pre_motion_in_either_delivery_order() {
        use super::super::test_support::{hook_pointer, raw_pointer};
        for raw_first in [true, false] {
            let mut matcher = InputMatcher::new();
            let mut raw = raw_pointer();
            raw.x = 1;
            let mut opened = Vec::new();
            for is_raw in [raw_first, !raw_first] {
                let changes = if is_raw {
                    push(&mut matcher, InputSample::RawPointer(raw), 1_000)
                } else {
                    push(&mut matcher, hook_pointer(0x0200, 0), 2_000)
                };
                if is_raw { assert!(changes.is_empty()); }
                opened.extend(changes);
            }
            let [ProvisionalInputChange::Opened(request)] = opened.as_slice() else { panic!("expected one hook request") };
            assert_eq!(request.kind, ProvisionalInputKind::PreMotion);
            assert_eq!(request.time.recv_t_us, SessionTimeUs(2_000));
            let result = steps(&mut matcher, 100_000);
            assert_eq!(rows(&result), [Some((Correlation::Matched, 2))]);
            let InputStep::Record(row) = &result[0] else { panic!("expected motion") };
            assert!(row.slots().filter_map(|s| s.observation).eq([request.id]));
        }
    }

    #[test]
    fn pointer_keeps_the_display_without_a_capture_route() {
        use super::super::{NormalizedInput, test_support::hook_pointer};
        let mut matcher = InputMatcher::new();
        let missing = Evidence::Unavailable(UnavailableReason::UnselectedMonitor);
        matcher.push(collected(hook_pointer(0x0201, 0), 10, None), AdmissionEpoch(1), time(10), None,
            |_| None, |_| (Evidence::Observed(MonitorId(6)), missing),
            (Evidence::Unavailable(UnavailableReason::NotObserved), Evidence::Unavailable(UnavailableReason::NotObserved)), |_| {}).unwrap();
        let mut records = steps(&mut matcher, 100_000).into_iter();
        let Some(InputStep::Record(row)) = records.next() else { panic!("missing button"); };
        let points = NormalizedInput::new(row, false, |_, _| None).pointer.unwrap().points;
        assert_eq!(points.monitor, Evidence::Observed(MonitorId(6)));
        assert_eq!(points.geometry, missing);
    }

    #[test]
    fn removal_pressure_keeps_the_newest_without_synthetic_gaps() {
        let mut matcher = InputMatcher::new();
        let limit = crate::protocol::ipc::MAX_INPUT_DEVICES as i64;
        for at in 0..=limit {
            let receipt = Receipt { sequence: SourceSequence(at as u64), qpc: QpcTick(at), message_tick_ms: None };
            matcher.remove_device(DeviceId(1), receipt, SessionTimeUs(at));
        }
        assert!(matcher.removals.keys().map(|order| order.time.0).eq(1..=limit));
        assert!(matcher.discard().gaps.is_empty());
    }

    #[test]
    fn r17_collector_sequence_multi_order_and_loss() {
        use super::super::test_support::{hook_pointer, raw_pointer};
        // The helper may deliver evidence early. Raw progress still follows
        // the complete WM_INPUT drain. No partial prefix may escape.
        for button in [false, true] {
            for hz in [125, 250, 500, 1000, 2000, 4000, 8000] {
                for missing in [None, Some((true, 0)), Some((false, 3)), Some((true, 7))] {
                    let replay = |portions: bool, hook_first: bool| {
                        let mut m = InputMatcher::new();
                        let mut deferred = Vec::new();
                        for i in 0..8 {
                            let t = 1000 + i * (1_000_000 / hz);
                            let mut pointer = raw_pointer();
                            pointer.button_flags = if i % 2 == 0 { 1 } else { 2 };
                            let r = if button { InputSample::RawPointer(pointer) } else { raw(t).0 };
                            let h = if button { hook_pointer(if i % 2 == 0 { 0x201 } else { 0x202 }, 0) }
                                else { hook(t + 50).0 };
                            for is_raw in [!hook_first, hook_first] {
                                if missing == Some((is_raw, i)) { continue; }
                                if is_raw && !portions { deferred.push((r.clone(), t)); }
                                else if is_raw { push(&mut m, r.clone(), t); }
                                else { push(&mut m, h.clone(), t + 50); }
                            }
                            assert!(m.ready(SessionTimeUs(i64::MAX)).is_none());
                        }
                        for (sample, t) in deferred { push(&mut m, sample, t); }
                        let result = steps(&mut m, 200_000);
                        assert!(m.ready(SessionTimeUs(200_000)).is_none());
                        result.iter().map(|step| {
                            let InputStep::Record(row) = step else { panic!("unexpected step") };
                            (row.correlation, row.first.time.recv_t_us.0, row.records().map(|slot|
                                (slot.packet.sample.producer().index(), slot.packet.receipt.qpc.0, slot.part)
                            ).collect::<Vec<_>>())
                        }).collect::<Vec<_>>()
                    };
                    let reference = replay(false, true);
                    assert!(!reference.is_empty());
                    if missing.is_none() {
                        assert_eq!(reference.len(), 8);
                        assert!(reference.iter().all(|(c, _, ids)| *c == Correlation::Matched && ids.len() == 2));
                    }
                    for hook_first in [false, true] {
                        assert_eq!(reference, replay(true, hook_first),
                            "button={button} hz={hz} missing={missing:?} hook_first={hook_first}");
                    }
                }
            }
        }
    }

    #[test]
    fn r17_joint_origin_shipping_sequence() {
        let repeated = || matcher([raw(1_000), hook(1_100), raw(5_000), hook(5_100)]);
        let mut active = repeated();
        let mut old = repeated();
        old.multi_only = true;
        assert!(steps(&mut old, 5_101).is_empty());
        assert_eq!(rows(&steps(&mut old, 30_000)), [Some((Correlation::Ambiguous, 1)); 2]);
        assert_eq!(rows(&steps(&mut active, 5_101)), [Some((Correlation::Matched, 2)); 2]);
        let mut split = matcher([hook(1_000)]);
        assert!(steps(&mut split, 1_045).is_empty());
        push(&mut split, raw(1_175).0, 1_175);
        assert_eq!(rows(&steps(&mut split, 1_176)), [Some((Correlation::Matched, 2))]);
    }

    #[cfg(feature="dev-log")]
    #[test]
    fn r17_joint_origin_tick_diagnostics_only() {
        let mut m = InputMatcher::new();
        for (i, tick) in [Some(19), Some(20), None].into_iter().enumerate() {
            let at = 1_000 + i as i64 * 2_000;
            for (sample, t, ms) in [(raw(at).0, at, tick), (hook(at+1).0, at+1, Some(19))] {
                let route = (Evidence::Unavailable(UnavailableReason::NotObserved),
                             Evidence::Unavailable(UnavailableReason::NotObserved));
                m.push(collected(sample, t, ms), AdmissionEpoch(1), time(t), None, |_| None,
                    |_| route, route, |_| {}).unwrap();
            }
            assert_eq!(rows(&steps(&mut m, at+2)), [Some((Correlation::Matched, 2))]);
        }
        let log = crate::devlog::capture_fixture(|| {
            let _ = m.discard();
            let _ = m.discard();
        });
        assert_eq!(log.matches("sequence_multi runs=").count(), 1);
        assert!(log.contains("sequence_multi runs=3 tick_equal=1 tick_unequal=1 tick_missing=1"));
    }

    #[test]
    fn matcher_scenarios() {
        // An already available complete sequence has no additional time
        // filter. Multi retains its original inclusive candidate radius.
        for at in [21_000, 21_001] {
            let mut active = matcher([raw(1_000), hook(at)]);
            let mut baseline = matcher([raw(1_000), hook(at)]);
            baseline.multi_only = true;
            assert_eq!(rows(&steps(&mut active, 1_000_000)), [Some((Correlation::Matched, 2))]);
            let old = rows(&steps(&mut baseline, 1_000_000));
            if at == 21_000 {
                assert_eq!(old, [Some((Correlation::Matched, 2))]);
            } else {
                assert_eq!(old, [Some((Correlation::Unmatched, 1)); 2]);
            }
        }
        // A raw record without a scan code still matches, with lesser confidence.
        assert_eq!(rows(&steps(&mut matcher([(raw_key(A, 0, 0), 1_000), hook(2_000)]), 1_000_000)),
            [Some((Correlation::MissingScan, 2))]);

        // A lone record is decided only once every receipt within its window is known.
        let mut lone = matcher([raw(1_000)]);
        assert!(steps(&mut lone, 21_000).is_empty());
        assert_eq!(rows(&steps(&mut lone, 21_001)), [Some((Correlation::Unmatched, 1))]);

        // Two raw records and three hooks: one ambiguous row per raw record; only
        // the first carries the excess hook and absorbs the hooks.
        let ambiguous = steps(&mut matcher([raw(1_000), raw(2_000), hook(3_000), hook(4_000), hook(5_000)]), 1_000_000);
        let clusters: Vec<_> = ambiguous.iter().map(|step| match step {
            InputStep::Record(row) => (row.correlation, row.cluster.map(|cluster| (cluster.raw, cluster.hooks, cluster.excess_hooks)), row.absorbed.len()),
            _ => panic!("not a row"),
        }).collect();
        assert_eq!(clusters, [
            (Correlation::Ambiguous, Some((2, 3, 1)), 3),
            (Correlation::Ambiguous, Some((2, 3, 0)), 0),
        ]);

        // A gap between the two receipts separates them; both windows cross it.
        let mut gapped = matcher([raw(1_000), hook(5_000)]);
        gapped.gap(InputGap::logical(Producer::KeyboardHook, LossReason::NativeQueueOverflow, SessionTimeUs(3_000)));
        let gapped = steps(&mut gapped, 1_000_000);
        assert_eq!(rows(&gapped), [Some((Correlation::Discontinuous, 1)), None, Some((Correlation::Discontinuous, 1))]);
        assert!(matches!(gapped[1], InputStep::Gap(gap) if gap.reason == LossReason::NativeQueueOverflow));

        // Without producer progress a closing boundary cannot decide: undecidable once.
        let mut stalled = matcher([raw(1_000)]);
        assert!(matches!(stalled.finish(SessionTimeUs(1_000)),
            Some(InputStep::Undecidable { records, since }) if records.len() == 1 && since == SessionTimeUs(1_000)));
        assert!(stalled.finish(SessionTimeUs(1_000)).is_none());

        // A hook arrived first but has a later receipt than the following raw records.
        let first = MAX_PENDING as i64 + 10;
        let mut full = matcher([hook(first)].into_iter().chain((0..MAX_PENDING as i64 - 1).map(raw)));
        let oldest = full.slots.last_key_value().unwrap().1.observation.unwrap();
        let changes = push(&mut full, raw_key(A, 0x1e, 0), MAX_PENDING as i64);
        let [ProvisionalInputChange::Dropped(dropped), ProvisionalInputChange::Opened(opened)] = changes.as_slice()
            else { panic!("expected replacement of the oldest observation") };
        assert_eq!(*dropped, oldest);
        let discarded = full.discard();
        assert_eq!(discarded.pending.len(), MAX_PENDING);
        assert_eq!(discarded.pending[0].time.recv_t_us, SessionTimeUs(0));
        assert_eq!(discarded.pending.last().unwrap().observation, Some(opened.id));
        assert!(matches!(discarded.gaps.as_slice(), [gap] if gap.reason == LossReason::MatcherCapacity
            && gap.producer == Producer::KeyboardHook && gap.count == LossCount::Known(std::num::NonZeroU64::MIN)
            && gap.first() == SessionTimeUs(first)));
    }
}
