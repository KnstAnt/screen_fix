use std::collections::VecDeque;

use screen_fix_protocol::{QpcTick, ipc::elevated::{
    ContextEvidence, NativeObservation, ReadBinding, ReadUnavailable, VisitBinding, WindowNotice,
    runtime::Observation,
}};

use crate::util::keep_earlier;

use super::WORK_PER_POLL;

const CONTEXT_CAPACITY: usize = 1024;

pub(in crate::platform::windows) enum ContextDelivery {
    Observation(Observation),
    Rejected(ReadBinding, ReadUnavailable),
}

/// Stage deliveries until context progress covers them. On overflow only
/// the oldest delivery is removed. Source gaps remain ordinary deliveries.
#[derive(Default)]
pub(super) struct ContextQueue {
    items: VecDeque<(QpcTick, ContextDelivery)>,
}

impl ContextQueue {
    pub(super) fn push(&mut self, arrived: QpcTick, delivery: ContextDelivery) {
        if self.items.len() == CONTEXT_CAPACITY { self.items.pop_front(); }
        self.items.push_back((arrived, delivery));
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
        self.close_scope(cutoff, restrict, None);
    }

    pub(super) fn close_scope(&mut self, cutoff: &mut Option<QpcTick>, restrict: impl Fn(VisitBinding, QpcTick),
        keep: Option<VisitBinding>) {
        if let Some(notice) = self.notices().min_by_key(|notice| notice.first_qpc) {
            keep_earlier(cutoff, notice.first_qpc);
            restrict(notice.visit, notice.first_qpc);
        }
        if let Some(binding) = keep { self.reopen(binding); } else { self.items.clear(); }
    }

    pub(super) fn reopen(&mut self, binding: VisitBinding) {
        self.items.retain(|(_, delivery)| matches!(delivery,
            ContextDelivery::Observation(Observation::Item { evidence: ContextEvidence::PointerUia { read, .. }, .. })
                if crate::platform::windows::context::same_pointer_visit(read.binding.visit, binding)));
    }
}

#[test]
fn displaced_context_does_not_create_pressure_or_reorder_survivors() {
    use std::num::{NonZeroU32, NonZeroU64};
    use screen_fix_protocol::ipc::elevated::runtime::{ContextGap, ContextGapCause, ContextProducer};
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
        queue.push(stamp, ContextDelivery::Observation(Observation::Gap(gap)));
    };
    for index in 1..=CONTEXT_CAPACITY { push(&mut queue, index); }
    push(&mut queue, CONTEXT_CAPACITY + 1);
    push(&mut queue, CONTEXT_CAPACITY + 2);
    assert!(queue.items.iter().map(|(at, _)| at.0).eq((3..=CONTEXT_CAPACITY as i64 + 2).map(|i| i * 10)));
    let mut cutoff = None;
    queue.retire(&mut cutoff, |_, _| panic!("eviction manufactured a restriction"));
    assert_eq!(cutoff, None);
}
