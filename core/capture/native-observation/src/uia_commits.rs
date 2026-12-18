//! Finalized TextEdit evidence is copied before the callback returns.

use std::{
    mem::size_of,
    panic::RefUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Acquire},
    },
};

use windows::{
    Win32::{
        System::Com::{FADF_BSTR, SAFEARRAY},
        UI::Accessibility::{
            IUIAutomationElement, IUIAutomationTextEditTextChangedEventHandler,
            IUIAutomationTextEditTextChangedEventHandler_Impl, TextEditChangeType,
            TextEditChangeType_CompositionFinalized,
        },
    },
    core::{BSTR, Ref, implement},
};

use crate::{LossCounter, LossSpan};
use screen_fix_protocol::{
    FocusGeneration, QpcTick,
    ipc::elevated::{MAX_COMMIT_PARTS as MAX_PARTS, MAX_COMMIT_UTF16 as MAX_UTF16},
};

pub const CAPACITY: usize = 4;
/// Why a finalized TextEdit commit never reached a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitLossReason {
    /// Every slot was in use.
    Capacity,
    /// More than the bounded UTF-16 length.
    TooLong,
    /// More parts than the bound, or an unreadable part array.
    Parts,
    /// The scoped sender, foreground or callback deadline check failed (E3).
    Rejected,
    /// The subscription's focus generation or revision was no longer current.
    Stale,
}

impl CommitLossReason {
    const ALL: [Self; 5] = [Self::Capacity, Self::TooLong, Self::Parts, Self::Rejected, Self::Stale];

    /// The reason's position in `ALL`.
    const fn index(self) -> usize {
        self as usize
    }
}

const _: () = {
    let mut index = 0;
    while index < CommitLossReason::ALL.len() {
        assert!(CommitLossReason::ALL[index].index() == index);
        index += 1;
    }
};

/// Lost commits of one reason since the last drain, with their receipt bounds.
#[derive(Debug, Clone, Copy)]
pub struct CommitLoss {
    pub reason: CommitLossReason,
    pub span: LossSpan,
}

pub struct Commit {
    pub generation: FocusGeneration,
    pub revision: u64,
    pub receipt: QpcTick,
    pub text: String,
    /// False when the UTF-16 was invalid; `text` then has U+FFFD replacements.
    pub valid: bool,
}

#[cfg(feature = "dev-log")]
type Entry = (std::time::Instant, Commit);
#[cfg(not(feature = "dev-log"))]
type Entry = Commit;

pub struct Queue {
    wake: Option<Arc<crate::fifo::Wake>>,
    pending: concurrent_queue::ConcurrentQueue<Entry>,
    #[cfg(feature = "dev-log")]
    traffic: crate::fifo::Operation,
    #[cfg(feature = "dev-log")]
    peak: std::sync::atomic::AtomicUsize,
    lost: [LossCounter; CommitLossReason::ALL.len()],
}

impl Queue {
    pub fn new() -> Self { Self::with_wake(None) }

    pub fn with_wake(wake: Option<Arc<crate::fifo::Wake>>) -> Self {
        Self {
            wake,
            #[cfg(feature = "dev-log")]
            traffic: Default::default(),
            #[cfg(feature = "dev-log")]
            peak: Default::default(),
            pending: concurrent_queue::ConcurrentQueue::bounded(CAPACITY), lost: std::array::from_fn(|_| LossCounter::default()) }
    }

    /// Drain on the single context owner, per reason.
    pub fn take_loss(&self) -> Vec<CommitLoss> {
        CommitLossReason::ALL.into_iter().zip(&self.lost).filter_map(|(reason, lost)| {
            lost.take().map(|span| CommitLoss { reason, span })
        }).collect()
    }

    fn lose(&self, reason: CommitLossReason, receipt: i64) {
        self.lost[reason.index()].note(LossSpan::at(QpcTick(receipt)));
    }

    #[cfg(feature = "dev-log")]
    pub fn counts(&self) -> crate::fifo::Counts {
        use std::sync::atomic::Ordering::Relaxed;
        crate::fifo::Counts {
            submitted: self.traffic.attempts.load(Relaxed), received: self.traffic.received.load(Relaxed),
            evicted: self.traffic.replaced.load(Relaxed), disconnected: self.traffic.rejected_closed.load(Relaxed),
            capacity: CAPACITY, depth: self.pending.len(), observed_peak: self.peak.load(Relaxed),
            first_overflow_us: None, last_overflow_us: None, traffic: self.traffic.traffic(),
        }
    }

    /// Drain on the single context owner. Callback threads only publish.
    pub fn take(&self) -> Vec<Commit> {
        let items = (0..CAPACITY).map_while(|_| self.pending.pop().ok());
        #[cfg(feature = "dev-log")]
        let items = items.map(|(at, commit)| {
            use std::sync::atomic::Ordering::Relaxed;
            self.traffic.received.fetch_add(1, Relaxed);
            self.traffic.received_max.fetch_max(at.elapsed().as_micros().min(u128::from(u64::MAX - 1)) as u64 + 1, Relaxed);
            commit
        });
        let mut commits: Vec<_> = items.collect();
        commits.sort_by_key(|commit| commit.receipt);
        commits
    }
}

pub struct CommitScope {
    pub check_sender: Arc<dyn Fn(&IUIAutomationElement, QpcTick) -> bool + Send + Sync + RefUnwindSafe>,
    pub is_current: Arc<dyn Fn() -> bool + Send + Sync + RefUnwindSafe>,
}

#[implement(IUIAutomationTextEditTextChangedEventHandler)]
pub(super) struct Handler {
    pub generation: FocusGeneration,
    pub focus_revision: u64,
    pub desired: Arc<AtomicU64>,
    pub revision: Arc<AtomicU64>,
    pub queue: Arc<Queue>,
    pub scope: Option<CommitScope>,
}

impl IUIAutomationTextEditTextChangedEventHandler_Impl for Handler_Impl {
    fn HandleTextEditTextChangedEvent(
        &self, sender: Ref<'_, IUIAutomationElement>, kind: TextEditChangeType, strings: *const SAFEARRAY,
    ) -> windows::core::Result<()> {
        if kind == TextEditChangeType_CompositionFinalized {
            let _ = std::panic::catch_unwind(|| {
                let mut receipt = 0_i64;
                if unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut receipt) } != 0 {
                    // A finalized commit that is not kept is counted (E3).
                    if self.desired.load(Acquire) != self.generation.0 || self.revision.load(Acquire) != self.focus_revision {
                        self.queue.lose(CommitLossReason::Stale, receipt);
                        return;
                    }
                    if let Some(scope) = &self.scope
                        && !sender.as_ref().is_some_and(|sender| (scope.check_sender)(sender, QpcTick(receipt)))
                    {
                        self.queue.lose(CommitLossReason::Rejected, receipt);
                        return;
                    }
                    // UIA owns this immutable array for the callback's
                    // duration. No borrowed string or COM object is retained.
                    match unsafe { strings.as_ref().and_then(|array| array_parts(array)) } {
                        Some(parts) => self.store(receipt, parts),
                        None => self.queue.lose(CommitLossReason::Parts, receipt),
                    }
                }
            });
            if let Some(wake) = &self.queue.wake { wake.publish(); }
        }
        Ok(())
    }
}

// Own only the callback's copies. The SAFEARRAY belongs to UI Automation.
struct PendingText {
    units: Vec<u16>,
    text: String,
}

impl Drop for PendingText {
    fn drop(&mut self) {
        crate::erase(&mut self.units);
        crate::erase(&mut std::mem::take(&mut self.text).into_bytes());
    }
}

impl Handler {
    fn store(&self, receipt: i64, parts: &[BSTR]) {
        let mut length = 0_usize;
        for part in parts {
            let units: &[u16] = part;
            let Some(total) = length.checked_add(units.len()).filter(|total| *total <= MAX_UTF16) else {
                self.queue.lose(CommitLossReason::TooLong, receipt);
                return;
            };
            length = total;
        }
        if length == 0 {
            return;
        }
        let mut pending = PendingText { units: Vec::with_capacity(length), text: String::new() };
        for part in parts {
            pending.units.extend_from_slice(part);
        }
        let decoded = String::from_utf16(&pending.units);
        let valid = decoded.is_ok();
        pending.text = decoded.unwrap_or_else(|_| String::from_utf16_lossy(&pending.units));
        if self.scope.as_ref().is_some_and(|scope| !(scope.is_current)()) {
            self.queue.lose(CommitLossReason::Stale, receipt);
            return;
        }
        if self.desired.load(Acquire) != self.generation.0 || self.revision.load(Acquire) != self.focus_revision {
            self.queue.lose(CommitLossReason::Stale, receipt);
            return;
        }
        let commit = Commit { generation: self.generation, revision: self.focus_revision,
            receipt: QpcTick(receipt), text: std::mem::take(&mut pending.text), valid };
        // This private queue is never closed during the subscription lifetime.
        #[cfg(feature = "dev-log")]
        let commit = {
            self.queue.traffic.attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (std::time::Instant::now(), commit)
        };
        let delivery = self.queue.pending.force_push(commit);
        #[cfg(feature = "dev-log")]
        {
            use std::sync::atomic::Ordering::Relaxed;
            let traffic = &self.queue.traffic;
            if let Ok(replaced) = &delivery {
                traffic.accepted.fetch_add(1, Relaxed);
                self.queue.peak.fetch_max(if replaced.is_some() { CAPACITY } else { self.queue.pending.len() }, Relaxed);
                if let Some((at, _)) = replaced {
                    traffic.replaced.fetch_add(1, Relaxed);
                    traffic.replaced_max.fetch_max(at.elapsed().as_micros().min(u128::from(u64::MAX - 1)) as u64 + 1, Relaxed);
                }
            } else { traffic.rejected_closed.fetch_add(1, Relaxed); }
        }
        // R12 §27: account the displaced commit at its own receipt, without forwarding text.
        if let Ok(Some(displaced)) = delivery {
            #[cfg(feature = "dev-log")]
            let (_, displaced) = displaced;
            self.queue.lose(CommitLossReason::Capacity, displaced.receipt.0);
        }
    }
}

/// The BSTR elements of a one-dimensional SAFEARRAY. The dimension, element
/// type and bounded count are validated before the bound or the COM-owned
/// element buffer is read.
///
/// # Safety
///
/// `array` must be a live SAFEARRAY whose element buffer stays valid for the
/// returned borrow. UIA promises this for the duration of its synchronous
/// callback.
unsafe fn array_parts(array: &SAFEARRAY) -> Option<&[BSTR]> {
    if array.cDims != 1 || array.fFeatures.0 & FADF_BSTR.0 == 0
        || array.cbElements as usize != size_of::<BSTR>() || array.pvData.is_null()
    {
        return None;
    }
    let count = array.rgsabound[0].cElements as usize;
    if count > MAX_PARTS {
        return None;
    }
    // SAFETY: the caller guarantees a live array; its one dimension holds
    // `count` BSTR elements at `pvData`.
    Some(unsafe { std::slice::from_raw_parts(array.pvData.cast::<BSTR>(), count) })
}

#[cfg(test)]
mod pressure_tests {
    use super::*;

    fn handler(queue: &Arc<Queue>) -> Handler {
        Handler { generation: FocusGeneration(1), focus_revision: 1,
            desired: Arc::new(AtomicU64::new(1)), revision: Arc::new(AtomicU64::new(1)),
            queue: queue.clone(), scope: None }
    }

    #[test]
    fn capacity_loss_uses_only_displaced_receipts_before_sorting_survivors() {
        let queue = Arc::new(Queue::new());
        let handler = handler(&queue);
        for at in [13, 7, 90, 3] { handler.store(at, &[BSTR::from("a")]); }
        assert!(queue.take_loss().is_empty());
        for at in [200, 101] { handler.store(at, &[BSTR::from("b")]); }
        let lost = queue.take_loss();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].reason, CommitLossReason::Capacity);
        assert_eq!(lost[0].span, LossSpan { count: 2, first: QpcTick(7), last: QpcTick(13) });
        assert!(queue.take_loss().is_empty());
        assert_eq!(queue.take().into_iter().map(|commit| commit.receipt.0).collect::<Vec<_>>(),
            vec![3, 90, 101, 200]);
    }

    #[test]
    fn deferred_batches_retain_latest_commits_and_each_cause_count_and_receipt_bounds() {
        for offered in [10_i64, 100, 10_000] {
            let queue = Arc::new(Queue::new());
            let handler = handler(&queue);
            // Exercise the real callback storage while the owner refrains
            // from draining. Receipt order deliberately runs backwards.
            for receipt in (1..=offered).rev() {
                handler.store(receipt, &[BSTR::from("x")]);
                for reason in CommitLossReason::ALL { queue.lose(reason, receipt); }
            }
            assert_eq!(queue.pending.len(), CAPACITY);
            assert_eq!(queue.lost.len(), 5);
            let losses = queue.take_loss();
            assert_eq!(losses.len(), 5);
            for loss in losses {
                let expected = offered as u64 + if loss.reason == CommitLossReason::Capacity {
                    offered as u64 - CAPACITY as u64
                } else { 0 };
                assert_eq!(loss.span.count, expected);
                assert_eq!((loss.span.first.0, loss.span.last.0), (1, offered));
            }
            assert!(queue.take_loss().is_empty());
            let commits = queue.take();
            #[cfg(feature = "dev-log")]
            {
                let c = queue.counts();
                println!("PERF_FIFO uia_commit capacity={} initial={} depth={} peak={} attempts={} accepted={} received={} replaced={} merged={} closed={} received_max_us={:?} replaced_max_us={:?}",
                    c.capacity, c.traffic.initial_depth, c.depth, c.observed_peak, c.submitted, c.traffic.accepted,
                    c.received, c.traffic.replaced, c.traffic.merged, c.traffic.rejected_closed, c.traffic.received_max_us, c.traffic.replaced_max_us);
                assert_eq!(c.traffic.replaced, offered as u64 - CAPACITY as u64);
            }
            assert_eq!(commits.len(), CAPACITY);
            assert_eq!(commits.iter().map(|commit| commit.receipt.0).collect::<Vec<_>>(),
                (1..=CAPACITY as i64).collect::<Vec<_>>());
            assert!(commits.iter().all(|commit| commit.text == "x" && commit.generation == FocusGeneration(1)));
            handler.store(offered + 1, &[BSTR::from("y")]);
            let next = queue.take();
            assert_eq!(next.len(), 1);
            assert_eq!((next[0].receipt.0, next[0].text.as_str()), (offered + 1, "y"));
        }
    }
}
