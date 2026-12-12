use std::collections::VecDeque;

use screen_fix_native_observation::LossSpan;
use screen_fix_protocol::{QpcTick, ipc::elevated::{
    ContextEvidence, NativeObservation, ReadBinding, ReadUnavailable, VisitBinding, WindowNotice,
    runtime::{ContextProducer, Observation},
}};

use crate::util::keep_earlier;

use super::WORK_PER_POLL;

const CONTEXT_CAPACITY: usize = 1024;

pub(in crate::platform::windows) enum ContextDelivery {
    Observation(Observation),
    Rejected(ReadBinding, ReadUnavailable),
}

/// Collector context deliveries of the open visit, staged until the
/// collector's context progress covers them. What the staging cannot hold is
/// counted: a native notice as notice pressure, which revokes the visit, and
/// any other delivery as an optional loss.
#[derive(Default)]
pub(super) struct ContextQueue {
    items: VecDeque<(QpcTick, ContextDelivery)>,
    pressure: Option<LossSpan>,
    optional_dropped: Option<LossSpan>,
}

impl ContextQueue {
    /// Stage `delivery`, received at `arrived`. A notice the staging cannot
    /// hold restricts its visit before its first possible receipt.
    pub(super) fn push(&mut self, arrived: QpcTick, delivery: ContextDelivery, restrict: impl Fn(VisitBinding, QpcTick)) {
        let displaced = (self.items.len() == CONTEXT_CAPACITY)
            .then(|| self.items.pop_front().expect("full context queue").1);
        self.items.push_back((arrived, delivery));
        let Some(oldest) = displaced else { return };
        match oldest {
            ContextDelivery::Observation(Observation::Item {
                producer: ContextProducer::Notices, evidence: ContextEvidence::Notice(notice), ..
            }) => {
                restrict(notice.visit, notice.first_qpc);
                merge_loss(&mut self.pressure, LossSpan {
                    first: notice.first_qpc, last: notice.observed_qpc, count: 1,
                });
            }
            ContextDelivery::Observation(Observation::Gap(gap)) => {
                let pending = if gap.producer == ContextProducer::Notices {
                    &mut self.pressure
                } else {
                    &mut self.optional_dropped
                };
                merge_loss(pending, LossSpan { first: gap.first_qpc, last: gap.last_qpc, count: gap.count() });
            }
            ContextDelivery::Observation(Observation::Item { evidence, .. }) =>
                merge_loss(&mut self.optional_dropped, LossSpan::at(evidence.source().1)),
            ContextDelivery::Rejected(read, _) =>
                merge_loss(&mut self.optional_dropped, LossSpan::at(read.requested_qpc)),
            ContextDelivery::Observation(_) => {}
        }
    }

    /// Up to `WORK_PER_POLL` deliveries received through `at`, in receipt
    /// order. Evidence waits until the context progress (`before`) covers
    /// its source, and an optional delivery waits behind any optional one
    /// that waits. Evidence of a read past its deadline is a timed-out
    /// rejection.
    pub(super) fn ready(&mut self, before: Option<QpcTick>, at: QpcTick) -> Vec<(QpcTick, ContextDelivery)> {
        let mut ready = Vec::new();
        let mut retained = VecDeque::new();
        let mut optional_waiting = false;
        for _ in 0..self.items.len() {
            if ready.len() == WORK_PER_POLL { break; }
            let Some((arrived, item)) = self.items.pop_front() else { break; };
            let item = match &item {
                ContextDelivery::Observation(Observation::Item { evidence, .. }) => {
                    let essential = matches!(evidence, ContextEvidence::Notice(_));
                    let covered = before.is_some_and(|before| evidence.source().1 < before);
                    if arrived > at || (!essential && optional_waiting) || !covered {
                        optional_waiting |= !essential;
                        retained.push_back((arrived, item));
                        continue;
                    }
                    if let Some(read) = evidence.read_binding() && arrived >= read.deadline_qpc {
                        ContextDelivery::Rejected(read, ReadUnavailable::TimedOut)
                    } else {
                        item
                    }
                }
                _ if arrived > at || optional_waiting => {
                    retained.push_back((arrived, item));
                    continue;
                }
                _ => item,
            };
            ready.push((arrived, item));
        }
        retained.append(&mut self.items);
        self.items = retained;
        ready
    }

    /// Whether evidence of `expected` arrived before its deadline and waits here.
    pub(super) fn deferred_read(&self, expected: ReadBinding) -> bool {
        self.items.iter().any(|(arrived, item)| {
            *arrived < expected.deadline_qpc
                && matches!(item, ContextDelivery::Observation(Observation::Item { evidence, .. })
                    if evidence.read_binding() == Some(expected))
        })
    }

    fn notices(&self) -> impl Iterator<Item = &NativeObservation<WindowNotice>> + '_ {
        self.items.iter().filter_map(|(_, delivery)| match delivery {
            ContextDelivery::Observation(Observation::Item { evidence: ContextEvidence::Notice(notice), .. }) => Some(notice),
            _ => None,
        })
    }

    /// The first possible receipt of the earliest staged notice.
    pub(super) fn earliest_notice(&self) -> Option<QpcTick> {
        self.notices().map(|notice| notice.first_qpc).min()
    }

    /// Drop every staged delivery. An unmaterialized notice still ends its
    /// visit's coverage, and `cutoff`, before its first possible receipt.
    pub(super) fn retire(&mut self, cutoff: &mut Option<QpcTick>, restrict: impl Fn(VisitBinding, QpcTick)) {
        if let Some(notice) = self.notices().min_by_key(|notice| notice.first_qpc) {
            keep_earlier(cutoff, notice.first_qpc);
            restrict(notice.visit, notice.first_qpc);
        }
        self.items.clear();
    }

    /// Drop every staged delivery of a visit that opened anew.
    pub(super) fn clear(&mut self) {
        self.items.clear();
    }

    pub(super) fn pressure_first(&self) -> Option<QpcTick> {
        self.pressure.map(|span| span.first)
    }

    /// Classify each source before merging. Only lost notices invalidate input.
    pub(super) fn take_losses(&mut self, cutoff: Option<QpcTick>) -> (bool, Option<LossSpan>) {
        let admitted = |at| cutoff.is_none_or(|end| at <= end);
        let notice = self.pressure.take().filter(|span| admitted(span.first));
        let optional = self.optional_dropped.take().filter(|span| admitted(span.first));
        let mut loss = notice;
        if let Some(span) = optional { merge_loss(&mut loss, span); }
        (notice.is_some(), loss)
    }
}

// Position ranges can be disjoint or restart on a new visit.
fn merge_loss(pending: &mut Option<LossSpan>, loss: LossSpan) {
    match pending {
        Some(span) => span.merge(loss),
        None => *pending = Some(loss),
    }
}

#[test]
fn pressure_tracks_the_displaced_producer_and_preserves_survivor_order() {
    use std::num::{NonZeroU32, NonZeroU64};
    use screen_fix_protocol::ipc::elevated::runtime::{ContextGap, ContextGapCause};
    use screen_fix_protocol::{AdmissionEpoch, FocusGeneration, WindowId, ipc::{ProcessInstance, elevated::WindowInstance}};
    let visit = VisitBinding {
        epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN, witness_revision: 0,
        foreground: WindowInstance { window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 } },
        focus_generation: FocusGeneration(1), focus_revision: 0, resync_revision: NonZeroU64::MIN,
    };
    let mut queue = ContextQueue::default();
    let push = |queue: &mut ContextQueue, index: usize| {
        let stamp = QpcTick(index as i64 * 10);
        let position = NonZeroU64::new(index as u64 * 10).unwrap();
        let gap = ContextGap {
            visit, producer: if matches!(index, 2 | 3) { ContextProducer::Notices } else { ContextProducer::Automation },
            cause: ContextGapCause::Overflow, first_position: position,
            last_position: NonZeroU64::new(position.get() + 2).unwrap(),
            first_qpc: stamp, last_qpc: QpcTick(stamp.0 + 5),
        };
        queue.push(stamp, ContextDelivery::Observation(Observation::Gap(gap)), |_, _| unreachable!());
    };
    for index in 1..=CONTEXT_CAPACITY { push(&mut queue, index); }
    assert_eq!(queue.take_losses(None), (false, None));
    push(&mut queue, CONTEXT_CAPACITY + 1);
    assert_eq!(queue.take_losses(None), (false, Some(LossSpan { first: QpcTick(10), last: QpcTick(15), count: 3 })));
    push(&mut queue, CONTEXT_CAPACITY + 2);
    assert_eq!(queue.take_losses(Some(QpcTick(20))), (true, Some(LossSpan { first: QpcTick(20), last: QpcTick(25), count: 3 })));
    assert_eq!(queue.take_losses(None), (false, None));
    assert!(queue.items.iter().map(|(at, _)| at.0).eq((3..=CONTEXT_CAPACITY as i64 + 2).map(|i| i * 10)));

    let mut sparse = ContextQueue::default();
    for index in 2..=CONTEXT_CAPACITY + 3 { push(&mut sparse, index); }
    assert_eq!(sparse.pressure_first(), Some(QpcTick(20)));
    assert_eq!(sparse.take_losses(None), (true, Some(LossSpan { first: QpcTick(20), last: QpcTick(35), count: 6 })));
    assert_eq!(sparse.pressure_first(), None);

    let mut closing = ContextQueue::default();
    for index in 1..=CONTEXT_CAPACITY + 2 { push(&mut closing, index); }
    assert_eq!(closing.take_losses(Some(QpcTick(15))), (false, Some(LossSpan { first: QpcTick(10), last: QpcTick(15), count: 3 })));
    assert_eq!(closing.take_losses(None), (false, None));
}
