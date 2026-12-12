use std::{
    num::NonZeroU64,
    sync::{Arc, mpsc},
};

use screen_fix_native_observation::fifo;
use screen_fix_protocol::{
    QpcTick,
    ipc::elevated::{
        CommitEvidence, ContextEvidence, NativeObservation, VisitBinding, WindowNotice,
        runtime::{ContextGap, ContextGapCause, ContextProducer, Observation},
    },
};

use crate::win::{Failure, Result};
use super::{context::Delivery, grant::{BoundFocus, Grant}};

pub(super) const CAPACITY: usize = 1024;

pub(super) struct Item {
    pub(super) focus: BoundFocus,
    pub(super) grant: Arc<Grant>,
    pub(super) evidence: Observation,
    pub(super) allow_opening: bool,
    pub(super) delivery: Option<Delivery>,
}

#[derive(Clone)]
pub(super) struct Outbox {
    send: fifo::Sender<Item>,
    native_reads: mpsc::Sender<OwnerEvent>,
    owner_wake: Arc<fifo::Wake>,
}

pub(super) enum OwnerEvent {
    Read(NativeResult),
    HeldDelivered(screen_fix_protocol::ipc::elevated::ReadBinding, QpcTick),
}

pub(super) struct NativeResult {
    pub(super) grant: Arc<Grant>,
    pub(super) visit: VisitBinding,
    pub(super) evidence: ContextEvidence,
    pub(super) delivery: Delivery,
}

/// Owned by the sole worker publishing the corresponding producer stream.
#[derive(Default)]
pub(super) struct Positions {
    visit: Option<VisitBinding>,
    last: u64,
}

impl Outbox {
    pub(super) fn new(owner_wake: Arc<fifo::Wake>) -> (Self, fifo::Receiver<Item>, mpsc::Receiver<OwnerEvent>) {
        let (send, receive) = fifo::channel_with_capacity(Default::default(), CAPACITY);
        let (native_reads, results) = mpsc::channel();
        (Self { send, native_reads, owner_wake }, receive, results)
    }

    pub(super) fn held_delivery(&self) -> Delivery {
        Delivery::Held(self.native_reads.clone(), self.owner_wake.clone())
    }

    pub(super) fn publish_native(
        &self, positions: &mut Positions, grant: &Arc<Grant>, focus: &BoundFocus, visit: VisitBinding,
        evidence: ContextEvidence, allow_opening: bool, delivery: Option<Delivery>,
    ) -> Result<bool> {
        if focus.visit != visit || grant.stopped() || focus.abort.check().is_err() { return Ok(false); }
        let (position, _) = positions.reserve(visit, NonZeroU64::MIN)?;
        self.enqueue_observation(grant, focus, evidence, ContextProducer::NativeRead, position, allow_opening, delivery)
    }

    pub(super) fn publish_checked(
        &self, grant: &Arc<Grant>, focus: &BoundFocus, evidence: ContextEvidence,
        delivery: Delivery, positions: Option<&mut Positions>,
    ) -> Result<bool> {
        if grant.stopped() || focus.abort.check().is_err() { return Ok(false); }
        let visit = focus.visit;
        let producer = producer(&evidence);
        if producer == ContextProducer::NativeRead {
            self.native_reads.send(OwnerEvent::Read(NativeResult { grant: Arc::clone(grant), visit, evidence, delivery }))
                .map_err(|_| Failure::Transport)?;
            self.owner_wake.publish();
            return Ok(true);
        }
        let positions = positions.ok_or(Failure::Protocol)?;
        let (position, _) = positions.reserve(visit, NonZeroU64::MIN)?;
        self.enqueue_observation(grant, focus, evidence, producer, position, false, Some(delivery))
    }

    fn enqueue_observation(&self, grant: &Arc<Grant>, focus: &BoundFocus, evidence: ContextEvidence,
        producer: ContextProducer, position: NonZeroU64, allow_opening: bool, delivery: Option<Delivery>,
    ) -> Result<bool> {
        let evidence = Observation::Item { producer, position, evidence };
        self.enqueue(Item { focus: focus.clone(), grant: Arc::clone(grant), evidence, allow_opening, delivery }).map(|()| true)
    }

    pub(super) fn notice(&self, positions: &mut Positions, grant: &Arc<Grant>,
        focus: &BoundFocus, notice: NativeObservation<WindowNotice>,
    ) -> Result<bool> {
        let visit = focus.visit;
        if visit != notice.visit || grant.stopped() || focus.abort.check().is_err() { return Ok(false); }
        let (position, _) = positions.reserve(visit, NonZeroU64::MIN)?;
        self.enqueue_observation(grant, focus, ContextEvidence::Notice(notice), ContextProducer::Notices, position, false, None)
    }

    pub(super) fn commit(&self, positions: &mut Positions, grant: &Arc<Grant>,
        focus: &BoundFocus, commit: CommitEvidence, delivery: Delivery,
    ) -> Result<bool> {
        let visit = commit.binding.visit;
        if visit != focus.visit || grant.stopped() || focus.abort.check().is_err() { return Ok(false); }
        let (position, _) = positions.reserve(visit, NonZeroU64::MIN)?;
        self.enqueue_observation(grant, focus, ContextEvidence::Commit(commit), ContextProducer::TextEdit,
            position, false, Some(delivery))
    }

    pub(super) fn lost_commits(
        &self, positions: &mut Positions, grant: &Arc<Grant>, focus: &BoundFocus, cause: ContextGapCause,
        first_qpc: QpcTick, last_qpc: QpcTick, count: NonZeroU64,
    ) -> Result<()> {
        if grant.stopped() || focus.abort.check().is_err() { return Ok(()); }
        let visit = focus.visit;
        let producer = ContextProducer::TextEdit;
        let (first_position, last_position) = positions.reserve(visit, count)?;
        let gap = ContextGap {
            visit, producer, cause, first_position, last_position, first_qpc, last_qpc,
        };
        self.enqueue(Item { focus: focus.clone(), grant: Arc::clone(grant), evidence: Observation::Gap(gap), allow_opening: false, delivery: None })
    }

    pub(super) fn progress(&self, grant: &Arc<Grant>, focus: &BoundFocus, before_qpc: QpcTick, witness_qpc: QpcTick) -> Result<bool> {
        let visit = focus.visit;
        if grant.stopped() || focus.abort.check().is_err() { return Ok(false); }
        let item = Item {
            focus: focus.clone(), grant: Arc::clone(grant), evidence: Observation::Progress { visit, before_qpc, witness_qpc },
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

impl Positions {
    fn reserve(&mut self, visit: VisitBinding, count: NonZeroU64) -> Result<(NonZeroU64, NonZeroU64)> {
        if self.visit != Some(visit) {
            self.visit = Some(visit);
            self.last = 0;
        }
        reserve(&mut self.last, count)
    }
}

fn reserve(slot: &mut u64, count: NonZeroU64) -> Result<(NonZeroU64, NonZeroU64)> {
    let last = slot.checked_add(count.get()).and_then(NonZeroU64::new).ok_or(Failure::Protocol)?;
    let first = NonZeroU64::new(*slot + 1).ok_or(Failure::Protocol)?;
    *slot = last.get();
    Ok((first, last))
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

#[cfg(test)]
mod tests {
    use super::*;
    use screen_fix_protocol::{AdmissionEpoch, FocusGeneration, WindowId, ipc::{ProcessInstance, elevated::WindowInstance}};
    use std::num::NonZeroU32;

    #[test]
    fn positions_survive_eviction_and_restart_for_a_new_binding() {
        let visit = VisitBinding {
            epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN,
            witness_revision: 1, focus_generation: FocusGeneration(1), focus_revision: 1,
            resync_revision: NonZeroU64::MIN,
            foreground: WindowInstance {
                window: WindowId(1), thread: NonZeroU32::MIN,
                process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 },
            },
        };
        let mut edits = Positions::default();
        let mut notices = Positions::default();
        let (send, mut receive) = fifo::channel_with_capacity(Default::default(), 2);
        for count in [1, 3] {
            let (first_position, last_position) = edits.reserve(visit, NonZeroU64::new(count).unwrap()).unwrap();
            send.send(Observation::Gap(ContextGap {
                visit, producer: ContextProducer::TextEdit, cause: ContextGapCause::Overflow,
                first_position, last_position, first_qpc: QpcTick(10), last_qpc: QpcTick(11),
            }));
        }
        let progress = Observation::Progress { visit, before_qpc: QpcTick(12), witness_qpc: QpcTick(13) };
        send.send(progress.clone());
        let Observation::Gap(gap) = receive.try_recv().unwrap() else { panic!("missing gap") };
        assert_eq!((gap.first_position.get(), gap.last_position.get()), (2, 4));
        assert_eq!(receive.try_recv().unwrap(), progress);
        assert_eq!(edits.reserve(visit, NonZeroU64::MIN).unwrap().0.get(), 5);
        assert_eq!(notices.reserve(visit, NonZeroU64::MIN).unwrap().0.get(), 1);
        let reopened = VisitBinding { focus_revision: 2, ..visit };
        assert_eq!(edits.reserve(reopened, NonZeroU64::MIN).unwrap().0.get(), 1);
    }
}
