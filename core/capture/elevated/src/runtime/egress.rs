//! The two evidence egress lanes: granted input and context observations.

use std::{
    sync::Arc,
    time::Instant,
};

use screen_fix_native_observation::fifo;
use screen_fix_protocol::ipc::elevated::{
    ContextEvidence, GrantedInput, InputEvidence, VisitBinding,
    runtime::{CoverageReason, Observation, Record},
};

use crate::{deadline::Cancellation, win::{Failure, Result}};
use super::{
    Sender,
    grant::{BoundFocus, Grant, InputLoss, PublishedProgress},
    input,
    lifetime::{ProviderKind, qpc},
    outbox,
    timing::{ESSENTIAL_PROGRESS, GATE, POLL},
};

/// A queued egress record and its grant.
trait Outgoing {
    type Record: Record;

    fn grant(&self) -> &Arc<Grant>;

    fn focus(&self) -> &BoundFocus;

    /// The binding of the record, and whether it may leave while the grant
    /// is still opening.
    fn scope(&self) -> (VisitBinding, bool);

    fn record(&self) -> &Self::Record;

    /// A qualified group can still contain a delivery that lost its scope.
    fn gate(&mut self) -> Result<bool> { Ok(true) }

    /// Credits the coverage of a completely written record.
    fn sent(self, published: &mut PublishedProgress);
}

impl Outgoing for input::Item {
    type Record = GrantedInput;

    fn grant(&self) -> &Arc<Grant> { &self.grant }

    fn focus(&self) -> &BoundFocus { &self.focus }

    fn scope(&self) -> (VisitBinding, bool) { (self.record.visit, false) }

    fn record(&self) -> &GrantedInput { &self.record }

    fn sent(self, published: &mut PublishedProgress) {
        match self.record.evidence {
            InputEvidence::Progress(progress) => self.grant.input_progress(&self.focus, progress, published),
            // A gap carried from the previous binding only counts; a gap
            // reaching past the floor needs a resync (E3).
            InputEvidence::Gap(gap) => if let Ok(floor) = self.grant.read_floor(false) && gap.last_qpc > floor {
                self.grant.input_loss(&self.focus, InputLoss {
                    before: gap.first_qpc.max(floor), reason: CoverageReason::NativeGap, gap: Some(gap),
                });
            },
            _ => {}
        }
    }
}

impl Outgoing for outbox::Item {
    type Record = Observation;

    fn grant(&self) -> &Arc<Grant> { &self.grant }

    fn focus(&self) -> &BoundFocus { &self.focus }

    fn scope(&self) -> (VisitBinding, bool) { (self.focus.visit, self.allow_opening) }

    fn record(&self) -> &Observation { &self.evidence }

    /// A pending read or commit is rechecked under a provider-backed budget.
    fn gate(&mut self) -> Result<bool> {
        if let Some(delivery) = &self.delivery
            && !matches!(delivery, super::context::Delivery::Held(..))
        {
            if self.focus.abort.check().is_err() || self.grant.read_floor(false).is_err() {
                return Ok(false);
            }
            let lifetime = &self.grant.session().lifetime;
            let deadline = lifetime.after(qpc()?, GATE)?;
            let Some(_provider) = lifetime.provider(ProviderKind::Egress, deadline) else {
                return Err(Failure::Supervisor);
            };
            delivery.gate(&self.grant, &self.focus.abort, &mut self.evidence)?;
        }
        Ok(true)
    }

    fn sent(self, published: &mut PublishedProgress) {
        match self.evidence {
            Observation::Progress { before_qpc, .. } => self.grant.context_progress(&self.focus, before_qpc, published),
            Observation::Item { evidence: ContextEvidence::Held(read), .. } => {
                if let (Some(end), Some(super::context::Delivery::Held(send, wake))) = (read.completed_qpc, self.delivery) {
                    if send.send(outbox::OwnerEvent::HeldDelivered(read.binding, end)).is_ok() { wake.publish(); }
                }
            }
            _ => {}
        }
    }
}

/// The input egress lane.
pub(super) fn input_egress(
    cancel: &Cancellation, queue: fifo::Receiver<input::Item>, mut writer: Sender<GrantedInput>,
) -> Result<()> {
    egress(cancel, queue, input::SLOTS, &mut writer)
}

pub(super) fn context_egress(
    cancel: &Cancellation, queue: fifo::Receiver<outbox::Item>, mut writer: Sender<Observation>,
) -> Result<()> {
    egress(cancel, queue, outbox::CAPACITY, &mut writer)
}

fn egress<I: Outgoing>(
    cancel: &Cancellation, mut queue: fifo::Receiver<I>, capacity: usize, writer: &mut Sender<I::Record>,
) -> Result<()> {
    queue.bind();
    let mut published = PublishedProgress::default();
    let mut pending = Vec::new();
    while cancel.check().is_ok() {
        queue.wait(Some(Instant::now() + POLL));
        pending.extend(std::iter::from_fn(|| queue.try_recv().ok()).take(capacity));
        let mut scope = None;
        for (position, mut item) in pending.drain(..).enumerate() {
            if position != 0 && position % 256 == 0 {
                if cancel.check().is_err() { return Ok(()); }
            }
            let binding = item.scope();
            if scope.as_ref().is_none_or(|(grant, previous, _)| {
                !Arc::ptr_eq(grant, item.grant()) || *previous != binding
            }) {
                let grant = item.grant();
                let _ = grant.verify_token(); // Failure is latched for qualification.
                scope = Some((Arc::clone(grant), binding, grant.qualify_egress(item.focus(), binding.1)));
            }
            if let Some((_, _, true)) = &scope {
                if !item.gate()? { continue; }
                if writer.send_inner(item.record(), Instant::now() + ESSENTIAL_PROGRESS, Some((item.grant().cancellation(), &item.focus().abort)))? {
                    item.sent(&mut published);
                }
            }
        }
    }
    Ok(())
}
