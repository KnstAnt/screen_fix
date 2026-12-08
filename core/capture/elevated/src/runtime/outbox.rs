use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
};

use screen_fix_native_observation::fifo;
use screen_fix_protocol::{
    QpcTick,
    ipc::elevated::{
        ContextEvidence, VisitBinding,
        runtime::{ContextGap, ContextGapCause, ContextProducer, Observation},
    },
};

use crate::win::{Failure, Result};
use super::{context::Delivery, grant::Grant};

pub(super) const CAPACITY: usize = 1024;
const PRODUCERS: usize = ContextProducer::ALL.len();

pub(super) struct Item {
    pub(super) grant: Arc<Grant>,
    pub(super) visit: VisitBinding,
    pub(super) evidence: Observation,
    pub(super) allow_opening: bool,
    pub(super) delivery: Option<Delivery>,
}

#[derive(Clone)]
pub(super) struct Outbox {
    send: fifo::Sender<Item>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    visit: Option<VisitBinding>,
    positions: [u64; PRODUCERS],
}

impl Outbox {
    pub(super) fn new() -> (Self, fifo::Receiver<Item>) {
        let (send, receive) = fifo::channel_with_capacity(Default::default(), CAPACITY);
        (Self { send, state: Arc::new(Mutex::new(State::default())) }, receive)
    }

    pub(super) fn publish(
        &self, grant: &Arc<Grant>, visit: VisitBinding, evidence: ContextEvidence, allow_opening: bool,
    ) -> Result<bool> {
        self.publish_checked(grant, visit, evidence, allow_opening, None)
    }

    pub(super) fn publish_checked(
        &self, grant: &Arc<Grant>, visit: VisitBinding, evidence: ContextEvidence, allow_opening: bool,
        delivery: Option<Delivery>,
    ) -> Result<bool> {
        let producer = producer(&evidence);
        let mut state = self.state.lock().map_err(|_| Failure::Supervisor)?;
        if !state.select(grant, visit) { return Ok(false); }
        let first = state.reserve(producer, NonZeroU64::MIN)?.0;
        let evidence = Observation::Item { producer, position: first, evidence };
        let item = Item { grant: Arc::clone(grant), visit, evidence, allow_opening, delivery };
        self.enqueue(item).map(|()| true)
    }

    pub(super) fn lost(
        &self, grant: &Arc<Grant>, visit: VisitBinding, producer: ContextProducer, cause: ContextGapCause,
        first_qpc: QpcTick, last_qpc: QpcTick, count: NonZeroU64,
    ) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Failure::Supervisor)?;
        if !state.select(grant, visit) { return Ok(()); }
        let (first_position, last_position) = state.reserve(producer, count)?;
        let gap = ContextGap {
            visit, producer, cause, first_position, last_position, first_qpc, last_qpc,
        };
        self.enqueue(Item { grant: Arc::clone(grant), visit, evidence: Observation::Gap(gap), allow_opening: false, delivery: None })
    }

    pub(super) fn progress(&self, grant: &Arc<Grant>, visit: VisitBinding, before_qpc: QpcTick, witness_qpc: QpcTick) -> Result<bool> {
        let mut state = self.state.lock().map_err(|_| Failure::Supervisor)?;
        if !state.select(grant, visit) { return Ok(false); }
        let item = Item {
            grant: Arc::clone(grant), visit, evidence: Observation::Progress { visit, before_qpc, witness_qpc },
            allow_opening: false, delivery: None,
        };
        self.enqueue(item).map(|()| true)
    }

    fn enqueue(&self, item: Item) -> Result<()> {
        match self.send.send_counted(item, |_| ()) {
            fifo::Delivery::Queued | fifo::Delivery::Evicted(()) => Ok(()),
            fifo::Delivery::Closed => Err(Failure::Transport),
        }
    }
}

impl State {
    fn select(&mut self, grant: &Grant, visit: VisitBinding) -> bool {
        if grant.evidence_cancel(visit).is_none() { return false; }
        if self.visit != Some(visit) {
            self.visit = Some(visit);
            self.positions = [0; PRODUCERS];
        }
        true
    }

    fn reserve(&mut self, producer: ContextProducer, count: NonZeroU64) -> Result<(NonZeroU64, NonZeroU64)> {
        let slot = &mut self.positions[producer.index()];
        let last = slot.checked_add(count.get()).and_then(NonZeroU64::new).ok_or(Failure::Protocol)?;
        let first = NonZeroU64::new(*slot + 1).ok_or(Failure::Protocol)?;
        *slot = last.get();
        Ok((first, last))
    }
}

fn producer(evidence: &ContextEvidence) -> ContextProducer {
    match evidence {
        ContextEvidence::Notice(_) => ContextProducer::Notices,
        ContextEvidence::Window(_) => ContextProducer::NativeRead,
        ContextEvidence::NativeFocus(_) => ContextProducer::NativeRead,
        ContextEvidence::HungRead(_) => ContextProducer::NativeRead,
        ContextEvidence::ClipboardFence(_) => ContextProducer::NativeRead,
        ContextEvidence::Held(_) => ContextProducer::NativeRead,
        ContextEvidence::Rejected(_) => ContextProducer::NativeRead,
        ContextEvidence::FocusUia(_) | ContextEvidence::PointerUia { .. } =>
            ContextProducer::Automation,
        ContextEvidence::ImeFocus(_) | ContextEvidence::ImeKey { .. } =>
            ContextProducer::Ime,
        ContextEvidence::Commit(_) => ContextProducer::TextEdit,
    }
}
