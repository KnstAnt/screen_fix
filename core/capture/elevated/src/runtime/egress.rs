//! The two evidence egress lanes: granted input and context observations.

use std::{
    sync::Arc,
    time::Instant,
};

use screen_fix_native_observation::fifo;
use screen_fix_protocol::ipc::elevated::{
    GrantedInput, InputEvidence,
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

    fn allow_opening(&self) -> bool { false }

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


    fn record(&self) -> &GrantedInput { &self.record }

    fn sent(self, published: &mut PublishedProgress) {
        match self.record.evidence {
            InputEvidence::Progress(progress) => self.grant.input_progress(&self.focus, progress, published),
            // A gap carried from the previous binding only counts; a gap
            // reaching past the floor needs a resync (E3).
            InputEvidence::Gap(gap) => if let Ok(floor) = self.grant.read_floor(false)
                && let Some(loss) = native_gap_loss(gap, floor)
            {
                self.grant.input_loss(&self.focus, loss);
            },
            _ => {}
        }
    }
}

fn native_gap_loss(gap: screen_fix_protocol::ipc::ProducerGap, floor: screen_fix_protocol::QpcTick) -> Option<InputLoss> {
    (gap.last_qpc > floor).then_some(InputLoss {
        before: gap.first_qpc.max(floor), reason: CoverageReason::NativeGap, gap: Some(gap),
    })
}

#[test]
fn r17_elevated_motion_native_gap() {
    use screen_fix_protocol::{QpcTick, SourceSequence, ipc::{GapCause, Producer, ProducerGap}};
    for producer in [Producer::PointerHook, Producer::RawInput, Producer::KeyboardHook] {
        for cause in [GapCause::Overflow, GapCause::Malformed] {
            for (first, last, expected) in [(98, 100, None), (99, 101, Some(100)), (101, 102, Some(101))] {
                let gap = ProducerGap { producer, cause, first_sequence: SourceSequence(1),
                    last_sequence: SourceSequence(2), first_qpc: QpcTick(first), last_qpc: QpcTick(last) };
                let loss = native_gap_loss(gap, QpcTick(100));
                assert_eq!(loss.map(|item| item.before.0), expected);
                if let Some(item) = loss {
                    assert_eq!(item.reason, CoverageReason::NativeGap);
                    assert_eq!(item.gap, Some(gap));
                }
            }
        }
    }
}

impl Outgoing for outbox::Item {
    type Record = Observation;

    fn grant(&self) -> &Arc<Grant> { &self.grant }

    fn focus(&self) -> &BoundFocus { &self.focus }

    fn allow_opening(&self) -> bool { self.allow_opening }

    fn record(&self) -> &Observation { &self.evidence }

    /// A pending read or commit is rechecked under a provider-backed budget.
    fn gate(&mut self) -> Result<bool> {
        if let Some(delivery) = &self.delivery {
            if self.focus.abort.check().is_err() || self.grant.read_floor(false).is_err() {
                return Ok(false);
            }
            let lifetime = &self.grant.session().lifetime;
            let deadline = lifetime.after(qpc()?, GATE)?;
            let Some(provider) = lifetime.provider(ProviderKind::Egress, deadline) else {
                return Err(Failure::Supervisor);
            };
            let completed = delivery.gate(&self.grant, &self.focus.abort, &mut self.evidence)?;
            lifetime.provider_returned(&provider, completed)?;
        }
        Ok(true)
    }

    fn sent(self, published: &mut PublishedProgress) {
        if let Observation::Progress { before_qpc, .. } = self.evidence {
            self.grant.context_progress(&self.focus, before_qpc, published);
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
    while cancel.check().is_ok() && !queue.is_closed() {
        queue.wait(Some(Instant::now() + POLL));
        let batch = queue.depth().min(capacity);
        let mut scope: Option<Arc<Grant>> = None;
        for position in 0..batch {
            let Ok(mut item) = queue.try_recv() else { break };
            if queue.is_closed() { break; }
            if position != 0 && position % 256 == 0 {
                if cancel.check().is_err() { return Ok(()); }
            }
            if scope.as_ref().is_none_or(|previous| !Arc::ptr_eq(previous, item.grant())) {
                let grant = item.grant();
                let _ = grant.verify_token(); // Failure is latched for qualification.
                scope = Some(Arc::clone(grant));
            }
            // E3 scopes token inspection to a batch, but window, desktop
            // and foreground bindings apply to each outgoing record.
            if item.grant().qualify_egress(item.focus(), item.allow_opening()) {
                if !item.gate()? { continue; }
                if writer.send_inner(item.record(), Instant::now() + ESSENTIAL_PROGRESS, Some((item.grant().cancellation(), &item.focus().abort)), None)? {
                    item.sent(&mut published);
                }
            }
        }
    }
    // Links retains the pipe. A normal end of egress must leave control alive for Stopped.
    if queue.is_closed() { writer.0.cancel_on_drop = false; }
    Ok(())
}
