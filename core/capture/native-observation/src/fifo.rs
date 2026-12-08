//! The recorder's bounded event transport. Owners retain their existing job limits.
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use concurrent_queue::{ConcurrentQueue, PopError};
use std::{sync::{OnceLock, atomic::AtomicBool}, thread::{self, Thread}, time::Instant};

/// A single-owner event latch. The state survives foreign/native waits that
/// might consume a thread park token; publication precedes the wake.
#[derive(Default)]
pub struct Wake { pending: AtomicBool, owner: OnceLock<Thread> }
impl Wake {
    pub fn bind(&self) { let _ = self.owner.set(thread::current()); }
    pub fn publish(&self) {
        self.pending.store(true, Ordering::Release);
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
}

struct Shared<T> {
    queue: ConcurrentQueue<T>,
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
        let shared = &self.0.0;
        shared.submitted.fetch_add(1, Ordering::Relaxed);
        match shared.queue.force_push(value) {
            Ok(displaced) => {
                if displaced.is_some() { shared.evicted.fetch_add(1, Ordering::Relaxed); }
                let accounting = displaced.as_ref().map(loss);
                drop(displaced);
                shared.wake.publish();
                accounting.map_or(Delivery::Queued, Delivery::Evicted)
            }
            Err(value) => {
                shared.disconnected.fetch_add(1, Ordering::Relaxed);
                drop(value);
                Delivery::Closed
            }
        }
    }
    pub fn counts(&self) -> Counts { self.0.0.counts() }
}
impl<T> Receiver<T> {
    pub fn bind(&self) { self.0.wake.bind(); }
    pub fn is_closed(&self) -> bool { self.0.queue.is_closed() }
    pub fn is_empty(&self) -> bool { self.0.queue.is_empty() }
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
    fn counts(&self) -> Counts {
        // Live samples are independent observations, not a transaction.
        // Exact reconciliation is available after producers have stopped.
        Counts { submitted: self.submitted.load(Ordering::Relaxed),
            received: self.received.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            disconnected: self.disconnected.load(Ordering::Relaxed), depth: self.queue.len() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn receiver_close_releases_pending_and_rejects_later_operations_without_return() {
        let (send, recv) = channel(Arc::new(Wake::default()));
        send.send(1); send.send(2);
        drop(recv);
        send.send(3);
        let counts = send.counts();
        assert_eq!(counts, Counts { submitted: 3, received: 0, evicted: 0, disconnected: 3, depth: 0 });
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
