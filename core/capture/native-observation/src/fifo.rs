//! The recorder's bounded event transport. Owners retain their existing job limits.
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use concurrent_queue::{ConcurrentQueue, PopError};
use std::{sync::{OnceLock, atomic::AtomicBool}, thread::{self, Thread}, time::Instant};

/// A single-owner event latch. The state survives foreign/native waits that
/// might consume a thread park token; publication precedes the wake.
#[derive(Default)]
pub struct Wake { pending: AtomicBool, owner: OnceLock<Thread>, #[cfg(windows)] messages: Option<Arc<crate::wake::WakeEvent>> }
impl Wake {
    #[cfg(windows)]
    pub fn for_messages(event: Arc<crate::wake::WakeEvent>) -> Self {
        Self { messages: Some(event), ..Self::default() }
    }

    pub fn bind(&self) { let _ = self.owner.set(thread::current()); }
    pub fn publish(&self) {
        self.pending.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(event) = &self.messages { let _ = event.set(); }
        if let Some(owner) = self.owner.get() { owner.unpark(); }
    }
    pub fn take(&self) -> bool { self.pending.swap(false, Ordering::AcqRel) }
    pub fn wait(&self, deadline: Option<Instant>) {
        if self.pending.load(Ordering::Acquire) { return; }
        match deadline {
            Some(deadline) => thread::park_timeout(deadline.saturating_duration_since(Instant::now())),
            None => thread::park(),
        }
    }
}

pub const CAPACITY: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub submitted: u64,
    pub received: u64,
    pub evicted: u64,
    pub disconnected: u64,
    pub depth: usize,
    pub capacity: usize,
    #[cfg(feature = "dev-log")]
    pub observed_peak: usize,
    /// Elapsed microseconds since channel creation, sampled on displacement.
    #[cfg(feature = "dev-log")]
    pub first_overflow_us: Option<u64>,
    #[cfg(feature = "dev-log")]
    pub last_overflow_us: Option<u64>,
}

struct Shared<T> {
    queue: ConcurrentQueue<T>,
    #[cfg(feature = "dev-log")]
    created: Instant,
    #[cfg(feature = "dev-log")]
    peak: std::sync::atomic::AtomicUsize,
    #[cfg(feature = "dev-log")]
    first_overflow: AtomicU64,
    #[cfg(feature = "dev-log")]
    last_overflow: AtomicU64,
    wake: Arc<Wake>,
    submitted: AtomicU64,
    received: AtomicU64,
    evicted: AtomicU64,
    disconnected: AtomicU64,
}

// Only senders hold this Arc. Its ordinary last-owner Drop retains mpsc's
// disconnect wake without a second channel, lifecycle message or ACK.
struct Senders<T>(Arc<Shared<T>>);
impl<T> Drop for Senders<T> {
    fn drop(&mut self) {
        self.0.queue.close();
        self.0.wake.publish();
    }
}

pub struct Sender<T>(Arc<Senders<T>>);
pub struct Receiver<T>(Arc<Shared<T>>);

pub enum Delivery<M> { Queued, Evicted(M), Closed }

pub fn channel<T>(wake: Arc<Wake>) -> (Sender<T>, Receiver<T>) {
    channel_with_capacity(wake, CAPACITY)
}

pub fn channel_with_capacity<T>(wake: Arc<Wake>, capacity: usize) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared { queue: ConcurrentQueue::bounded(capacity), wake,
        #[cfg(feature = "dev-log")]
        created: Instant::now(),
        #[cfg(feature = "dev-log")]
        peak: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(feature = "dev-log")]
        first_overflow: AtomicU64::new(u64::MAX),
        #[cfg(feature = "dev-log")]
        last_overflow: AtomicU64::new(0),
        submitted: AtomicU64::new(0), received: AtomicU64::new(0),
        evicted: AtomicU64::new(0), disconnected: AtomicU64::new(0) });
    (Sender(Arc::new(Senders(shared.clone()))), Receiver(shared))
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}
impl<T> Sender<T> {
    /// Transfers the entire operation. Neither overflow nor disconnection
    /// returns its data; existing payload Drop releases its resources here.
    pub fn send(&self, value: T) {
        let _ = self.send_counted(value, |_| {});
    }

    /// The caller can account the displaced operation by its metadata without
    /// retaining its payload.
    pub fn send_counted<R>(&self, value: T, loss: impl FnOnce(&T) -> R) -> Delivery<R> {
        self.send_or_return(value, loss).unwrap_or(Delivery::Closed)
    }

    /// A producer handing off between owners can route the original value
    /// elsewhere if the previous receiver has already closed.
    pub fn send_or_return<R>(&self, value: T, loss: impl FnOnce(&T) -> R) -> Result<Delivery<R>, T> {
        let shared = &self.0.0;
        shared.submitted.fetch_add(1, Ordering::Relaxed);
        match shared.queue.force_push(value) {
            Ok(displaced) => {
                shared.record_push(displaced.is_some());
                let accounting = displaced.as_ref().map(loss);
                drop(displaced);
                shared.wake.publish();
                Ok(accounting.map_or(Delivery::Queued, Delivery::Evicted))
            }
            Err(value) => {
                shared.disconnected.fetch_add(1, Ordering::Relaxed);
                Err(value.into_inner())
            }
        }
    }
    /// Publish cumulative facts. Only the producer that removes an older batch
    /// owns its contribution; a concurrent consumer can never count it as well.
    pub fn send_merged(&self, mut value: T, merge: impl Fn(&mut T, T)) {
        use concurrent_queue::PushError;
        let shared = &self.0.0;
        shared.submitted.fetch_add(1, Ordering::Relaxed);
        loop {
            match shared.queue.push(value) {
                Ok(()) => { shared.record_push(false); shared.wake.publish(); return; }
                Err(PushError::Closed(_)) => {
                    shared.disconnected.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Err(PushError::Full(returned)) => value = returned,
            }
            if let Ok(older) = shared.queue.pop() {
                shared.record_push(true);
                merge(&mut value, older);
            }
        }
    }

    /// Observe channel closure without consuming any queued data.
    pub fn is_closed(&self) -> bool { self.0.0.queue.is_closed() }

    /// Stop new admissions while the owner drains the accepted tail.
    pub fn close(&self) { self.0.0.queue.close(); self.0.0.wake.publish(); }

    pub fn counts(&self) -> Counts { self.0.0.counts() }
}
impl<T> Receiver<T> {
    pub fn bind(&self) { self.0.wake.bind(); }
    pub fn is_closed(&self) -> bool { self.0.queue.is_closed() }
    pub fn is_empty(&self) -> bool { self.0.queue.is_empty() }
    /// Check closure first. A final send may follow an earlier empty poll.
    pub fn is_drained(&self) -> bool { self.is_closed() && self.is_empty() }
    /// A unique owner pops survivors in FIFO order. Wake consumption and the
    /// existing handler's bounded drain remain in that handler's event loop.
    pub fn try_recv(&mut self) -> Result<T, PopError> {
        self.0.queue.pop().inspect(|_| { self.0.received.fetch_add(1, Ordering::Relaxed); })
    }
    /// A native call can consume the park token. Keep the published latch
    /// authoritative across work between the last receive and this wait.
    pub fn wait(&self, deadline: Option<std::time::Instant>) {
        if !self.0.wake.take() && self.0.queue.is_empty() { self.0.wake.wait(deadline); }
    }
    pub fn counts(&self) -> Counts { self.0.counts() }
}
impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.0.queue.close();
        // After close no producer can refill this finite queue.
        while let Ok(value) = self.0.queue.pop() {
            self.0.disconnected.fetch_add(1, Ordering::Relaxed);
            drop(value);
        }
    }
}
impl<T> Shared<T> {
    fn record_push(&self, displaced: bool) {
        if displaced { self.evicted.fetch_add(1, Ordering::Relaxed); }
        #[cfg(feature = "dev-log")]
        {
            // Displacement proves the queue was full, even if the reader has run.
            let depth = if displaced {
                let elapsed = self.created.elapsed().as_micros().min(u128::from(u64::MAX - 1)) as u64;
                self.last_overflow.fetch_max(elapsed, Ordering::Relaxed);
                self.first_overflow.fetch_min(elapsed, Ordering::Release);
                self.queue.capacity().expect("bounded FIFO")
            } else {
                self.queue.len()
            };
            if depth > self.peak.load(Ordering::Relaxed) {
                self.peak.fetch_max(depth, Ordering::Relaxed);
            }
        }
    }

    fn counts(&self) -> Counts {
        // Live samples are independent observations, not a transaction.
        // Exact reconciliation is available after producers have stopped.
        #[cfg(feature = "dev-log")]
        let first = self.first_overflow.load(Ordering::Acquire);
        Counts {
            capacity: self.queue.capacity().expect("bounded FIFO"),
            #[cfg(feature = "dev-log")]
            observed_peak: self.peak.load(Ordering::Relaxed),
            #[cfg(feature = "dev-log")]
            first_overflow_us: (first != u64::MAX).then_some(first),
            #[cfg(feature = "dev-log")]
            last_overflow_us: (first != u64::MAX).then(|| self.last_overflow.load(Ordering::Relaxed)),
            submitted: self.submitted.load(Ordering::Relaxed),
            received: self.received.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            disconnected: self.disconnected.load(Ordering::Relaxed), depth: self.queue.len() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closing_a_sender_keeps_the_request_visible_to_the_receiver() {
        let (send, mut receive) = channel_with_capacity(Default::default(), 1);
        let observer = send.clone();
        assert!(!observer.is_closed());
        assert!(receive.is_empty());
        assert!(!receive.is_drained());
        send.send(());
        send.close();
        assert!(observer.is_closed());
        assert!(!receive.is_drained());
        assert_eq!(receive.try_recv(), Ok(()));
        assert!(receive.is_drained());
        assert_eq!(receive.try_recv(), Err(PopError::Closed));
    }

    #[test]
    fn final_requests_after_an_empty_poll_survive_last_sender_drop() {
        let (first, mut receive) = channel_with_capacity(Default::default(), 2);
        let last = first.clone();
        assert_eq!(receive.try_recv(), Err(PopError::Empty));
        first.send(1);
        drop(first);
        last.send(2);
        drop(last);
        assert!(receive.is_closed());
        assert!(!receive.is_drained());
        assert_eq!(receive.try_recv(), Ok(1));
        assert!(!receive.is_drained());
        assert_eq!(receive.try_recv(), Ok(2));
        assert!(receive.is_drained());
    }

    #[test]
    fn overflow_discards_oldest_whole_operation_and_keeps_survivor_order() {
        struct Packet { id: usize, rows: Vec<usize>, released: Arc<AtomicU64> }
        impl Drop for Packet { fn drop(&mut self) { self.released.fetch_add(1, Ordering::Relaxed); } }
        let released = Arc::new(AtomicU64::new(0));
        let wake = Arc::new(Wake::default());
        let (send, mut recv) = channel(wake.clone());
        for id in 0..CAPACITY + 3 {
            send.send(Packet { id, rows: vec![id, id], released: released.clone() });
        }
        assert_eq!(released.load(Ordering::Relaxed), 3);
        assert_eq!(send.counts().evicted, 3);
        assert_eq!(send.counts().depth, CAPACITY);
        assert!(wake.take());
        for id in 3..CAPACITY + 3 {
            let packet = recv.try_recv().unwrap();
            assert_eq!(packet.id, id);
            assert_eq!(packet.rows, [id, id]);
        }
        assert_eq!(recv.try_recv().err(), Some(PopError::Empty));
        assert_eq!(recv.counts().received, CAPACITY as u64);
        assert_eq!(released.load(Ordering::Relaxed), (CAPACITY + 3) as u64);
    }
    #[test]
    fn slow_reader_keeps_current_grant_and_loses_only_oldest_waiting_receipts() {
        let (send, mut receive) = channel(Default::default());
        for id in 0..CAPACITY { send.send((id, usize::MAX - id)); }
        let current = receive.try_recv().unwrap();
        let mut losses = Vec::new();
        for id in CAPACITY..CAPACITY + 3 {
            if let Delivery::Evicted(receipt) = send.send_counted((id, usize::MAX - id), |old| old.1) {
                losses.push(receipt);
            }
        }
        assert_eq!(current, (0, usize::MAX));
        assert_eq!(losses, [usize::MAX - 1, usize::MAX - 2]);
        drop(send);
        for id in 3..CAPACITY + 3 {
            assert_eq!(receive.try_recv(), Ok((id, usize::MAX - id)));
        }
        assert!(receive.is_drained());
    }

    #[test]
    fn capacity_256_drops_oldest_and_preserves_survivors_on_close() {
        let (send, mut recv) = channel_with_capacity(Arc::new(Wake::default()), 256);
        for sequence in 0..258 { send.send(sequence); }
        drop(send);
        for sequence in 2..258 { assert_eq!(recv.try_recv(), Ok(sequence)); }
        assert_eq!(recv.try_recv(), Err(PopError::Closed));
    }
    #[test]
    fn loss_accounting_names_the_oldest_displaced_packet() {
        let (send, mut recv) = channel(Arc::new(Wake::default()));
        for pts in 0..CAPACITY { send.send(pts); }
        assert!(matches!(send.send_counted(1000, |pts| *pts), Delivery::Evicted(0)));
        assert_eq!(recv.try_recv(), Ok(1));
        drop(recv);
        assert!(matches!(send.send_counted(1001, |_| unreachable!()), Delivery::Closed));
    }
    #[test]
    fn surviving_progress_can_be_read_before_eviction_accounting_finishes() {
        let (send, mut recv) = channel(Arc::new(Wake::default()));
        for sequence in 0..CAPACITY { send.send(sequence); }
        // Model the receiver running immediately after force_push. The existing
        // progress record behind the displaced input is already observable.
        let delivery = send.send_counted(CAPACITY, |displaced| {
            assert_eq!(recv.try_recv(), Ok(1));
            *displaced
        });
        assert!(matches!(delivery, Delivery::Evicted(0)));
    }

    #[test]
    fn last_sender_closes_and_wakes_but_preserves_accepted_tail() {
        let wake = Arc::new(Wake::default());
        let (send, mut recv) = channel(wake.clone());
        let second = send.clone();
        send.send(1);
        assert!(wake.take());
        drop(send);
        assert!(!wake.take());
        drop(second);
        assert!(wake.take());
        assert_eq!(recv.try_recv(), Ok(1));
        assert_eq!(recv.try_recv(), Err(PopError::Closed));
    }
    #[test]
    fn explicit_close_wakes_idle_receiver_before_owner_joins() {
        let wake = Arc::new(Wake::default());
        let (send, mut recv) = channel::<u8>(wake.clone());
        recv.bind();
        assert_eq!(recv.try_recv(), Err(PopError::Empty));
        send.close();
        assert!(wake.take());
        assert_eq!(recv.try_recv(), Err(PopError::Closed));
    }

    #[test]
    fn receiver_close_releases_pending_and_rejects_later_operations_without_return() {
        let (send, recv) = channel(Arc::new(Wake::default()));
        send.send(1); send.send(2);
        drop(recv);
        send.send(3);
        let counts = send.counts();
        assert_eq!((counts.submitted, counts.received, counts.evicted, counts.disconnected, counts.depth), (3, 0, 0, 3, 0));
        assert_eq!(counts.capacity, CAPACITY);
        #[cfg(feature = "dev-log")]
        assert_eq!((counts.observed_peak, counts.first_overflow_us, counts.last_overflow_us), (2, None, None));
    }
    #[cfg(feature = "dev-log")]
    #[test]
    fn overflow_times_cover_replacement_and_cumulative_merge() {
        let (send, mut recv) = channel_with_capacity(Default::default(), 1);
        send.send(1_u64);
        send.send(2);
        let first = recv.counts();
        assert_eq!(first.observed_peak, 1);
        assert_eq!(first.first_overflow_us, first.last_overflow_us);
        assert!(first.first_overflow_us.is_some());
        send.send_merged(3, |new, old| *new += old);
        assert_eq!(recv.try_recv(), Ok(5));
        let end = recv.counts();
        assert_eq!((end.capacity, end.depth, end.observed_peak, end.evicted), (1, 0, 1, 2));
        assert_eq!(end.first_overflow_us, first.first_overflow_us);
        assert!(end.last_overflow_us >= first.last_overflow_us);
    }

    #[test]
    fn concurrent_producers_keep_finite_tail_and_reconcile_losses() {
        let (send, mut recv) = channel(Arc::new(Wake::default()));
        let other = send.clone();
        let first = std::thread::spawn(move || { for id in 0..1_000 { send.send((0, id)); } });
        let second = std::thread::spawn(move || { for id in 0..1_000 { other.send((1, id)); } });
        first.join().unwrap(); second.join().unwrap();
        let mut last = [None, None];
        let mut received = 0;
        while let Ok((producer, id)) = recv.try_recv() {
            assert!(last[producer].is_none_or(|old| old < id));
            last[producer] = Some(id);
            received += 1;
        }
        assert_eq!(received, CAPACITY);
        assert_eq!(recv.try_recv(), Err(PopError::Closed));
        let counts = recv.counts();
        assert_eq!(counts.submitted, 2_000);
        assert_eq!(counts.evicted, 2_000 - CAPACITY as u64);
        assert_eq!(counts.submitted, counts.received + counts.evicted + counts.disconnected);
        assert_eq!(counts.depth, 0);
    }

}
