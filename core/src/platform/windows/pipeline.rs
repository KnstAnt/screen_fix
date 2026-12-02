//! E2: bounded readiness routing. Domain owners and their queues remain authoritative.
use std::{io, sync::{Arc, Mutex, OnceLock, PoisonError, atomic::{AtomicBool, AtomicU64, Ordering}},
    thread::{self, JoinHandle, Thread}, time::Instant};
use crate::protocol::MonitorId;

#[derive(Clone, Copy)]
pub(super) enum Event { Control = 1, Policy = 2, Input = 4, Topology = 8, Video = 16, Wgc = 64 }
const DEADLINE: u32 = 32;
const REASON_BITS: u32 = 7;
const REASON_MASK: u64 = (1 << REASON_BITS) - 1;

#[derive(Clone, Default)]
pub(super) struct Notify(Option<Arc<Pipeline>>);
impl Notify {
    pub fn publish(&self, event: Event) {
        if let Some(pipeline) = &self.0 {
            pipeline.pending.offer(event as u32);
            pipeline.wake();
        }
    }
}

// Timestamp and bits are one atomic publication, so coalescing cannot detach
// the diagnostic start time from its notification batch.
struct Pending {
    word: AtomicU64,
    #[cfg(feature = "dev-log")] origin: Instant,
}
impl Pending {
    fn new() -> Self { Self { word: AtomicU64::new(0), #[cfg(feature = "dev-log")] origin: Instant::now() } }
    fn offer(&self, bits: u32) {
        #[cfg(feature = "dev-log")]
        let stamp = (self.origin.elapsed().as_micros().min((u64::MAX >> REASON_BITS) as u128) as u64) << REASON_BITS;
        #[cfg(not(feature = "dev-log"))]
        let stamp = 0;
        let _ = self.word.fetch_update(Ordering::Release, Ordering::Relaxed, |old|
            Some(if old & REASON_MASK == 0 { stamp | u64::from(bits) } else { old | u64::from(bits) }));
    }
    fn bits(&self) -> u32 { (self.word.load(Ordering::Acquire) & REASON_MASK) as u32 }
}

#[derive(Default)]
struct Mailbox {
    bits: u32,
    #[cfg(feature = "dev-log")] since: Option<Instant>,
    #[cfg(feature = "dev-log")] publish_route_us: u64,
}
impl Mailbox {
    fn offer(&mut self, bits: u32, #[cfg(feature = "dev-log")] now: Instant, #[cfg(feature = "dev-log")] publish_route_us: u64) -> bool {
        if bits == 0 { return false; }
        let first = self.bits == 0;
        self.bits |= bits;
        #[cfg(feature = "dev-log")]
        { if first { self.since = Some(now); }
          self.publish_route_us = self.publish_route_us.max(publish_route_us); }
        first
    }
}
struct Slot {
    id: MonitorId,
    owner: Mutex<Option<Thread>>,
    mailbox: Mutex<Mailbox>,
    deadline: Mutex<Option<Instant>>,
}

pub(super) struct Pipeline {
    slots: Vec<Slot>,
    pending: Pending,
    stopping: AtomicBool,
    dispatcher: OnceLock<Thread>,
}
impl Pipeline {
    fn new(ids: impl Iterator<Item = MonitorId>) -> Self {
        Self { slots: ids.map(|id| Slot { id, owner: Mutex::new(None),
            mailbox: Mutex::new(Mailbox::default()), deadline: Mutex::new(None) }).collect(),
            pending: Pending::new(), stopping: AtomicBool::new(false), dispatcher: OnceLock::new() }
    }
    fn wake(&self) {
        // unpark retains a token if publication precedes park. No reset race, no polling.
        if let Some(dispatcher) = self.dispatcher.get() { dispatcher.unpark(); }
    }
    pub fn notifier(self: &Arc<Self>) -> Notify { Notify(Some(self.clone())) }
    pub fn register(self: &Arc<Self>, id: MonitorId) -> Result<Owner, &'static str> {
        let index = self.slots.iter().position(|slot| slot.id == id).ok_or("unknown pipeline monitor")?;
        let slot = &self.slots[index];
        let mut owner = slot.owner.lock().unwrap_or_else(PoisonError::into_inner);
        if owner.is_some() { return Err("pipeline monitor already has an owner"); }
        *owner = Some(thread::current());
        drop(owner);
        // Initial state is reread even if publishers ran before registration.
        self.notifier().publish(Event::Control);
        Ok(Owner { pipeline: self.clone(), index, #[cfg(feature = "dev-log")] metrics: std::cell::RefCell::new(Metrics::default()) })
    }
    fn dispatch(&self, now: Instant, cursor: &mut usize) -> Option<Instant> {
        let batch = self.pending.word.swap(0, Ordering::AcqRel);
        let bits = (batch & REASON_MASK) as u32;
        #[cfg(feature = "dev-log")]
        let publish_route_us = if bits == 0 { 0 } else {
            (self.pending.origin.elapsed().as_micros().min(u64::MAX as u128) as u64).saturating_sub(batch >> REASON_BITS)
        };
        let mut next = None;
        for offset in 0..self.slots.len() {
            let index = (*cursor + offset) % self.slots.len();
            let slot = &self.slots[index];
            let mut deadline = slot.deadline.lock().unwrap_or_else(PoisonError::into_inner);
            let expired = deadline.is_some_and(|at| at <= now);
            if expired { *deadline = None; }
            if let Some(at) = *deadline { next = Some(next.map_or(at, |old: Instant| old.min(at))); }
            drop(deadline);
            let reasons = bits | if expired { DEADLINE } else { 0 };
            if reasons != 0 {
                // The guard covers registration/removal only; never native work.
                let owner = slot.owner.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(owner) = owner.as_ref() {
                    let first = slot.mailbox.lock().unwrap_or_else(PoisonError::into_inner).offer(reasons, #[cfg(feature = "dev-log")] now, #[cfg(feature = "dev-log")] publish_route_us);
                    if first { owner.unpark(); }
                }
            }
        }
        if !self.slots.is_empty() { *cursor = (*cursor + 1) % self.slots.len(); }
        next
    }
}

/// One coalescing readiness mailbox per configured capture owner. No images here.
pub(super) struct Owner {
    pipeline: Arc<Pipeline>, index: usize,
    #[cfg(feature = "dev-log")] metrics: std::cell::RefCell<Metrics>,
}
#[cfg(feature = "dev-log")]
#[derive(Default)]
struct Metrics { count: u64, reasons: u32, publish_route_max_us: u64, route_service_max_us: u128, last: Option<Instant> }
#[cfg(feature = "dev-log")]
impl Metrics {
    fn flush(&mut self, monitor: MonitorId) {
        if self.count == 0 { return; }
        crate::devlog::devlog!("pipeline", "monitor={} serviced={} reasons={} publish_route_max_us={} route_service_max_us={}",
            monitor.0, self.count, self.reasons, self.publish_route_max_us, self.route_service_max_us);
        self.count = 0; self.reasons = 0; self.publish_route_max_us = 0; self.route_service_max_us = 0;
        self.last = Some(Instant::now());
    }
}
impl Owner {
    #[cfg(test)]
    pub fn ready_bits(&self) -> u32 {
        self.pipeline.slots[self.index].mailbox.lock().unwrap_or_else(PoisonError::into_inner).bits
    }
    pub fn service(&self) {
        let mut mailbox = self.pipeline.slots[self.index].mailbox.lock().unwrap_or_else(PoisonError::into_inner);
        let _reasons = std::mem::take(&mut mailbox.bits);
        #[cfg(feature = "dev-log")]
        let timing = (mailbox.since.take(), std::mem::take(&mut mailbox.publish_route_us));
        drop(mailbox);
        #[cfg(feature = "dev-log")]
        if _reasons != 0 {
            let mut metrics = self.metrics.borrow_mut();
            metrics.count = metrics.count.saturating_add(1); metrics.reasons |= _reasons;
            metrics.publish_route_max_us = metrics.publish_route_max_us.max(timing.1);
            metrics.route_service_max_us = metrics.route_service_max_us.max(timing.0.map_or(0, |at| at.elapsed().as_micros()));
            if metrics.last.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(1)) {
                metrics.flush(self.pipeline.slots[self.index].id);
            }
        }
        // Existing owner rereads authoritative state after consuming readiness.
    }
    pub fn deadline(&self, at: Option<Instant>) {
        let mut deadline = self.pipeline.slots[self.index].deadline.lock().unwrap_or_else(PoisonError::into_inner);
        if *deadline != at {
            *deadline = at;
            drop(deadline);
            self.pipeline.wake();
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        let slot = &self.pipeline.slots[self.index];
        let mut owner = slot.owner.lock().unwrap_or_else(PoisonError::into_inner);
        *owner = None;
        *slot.mailbox.lock().unwrap_or_else(PoisonError::into_inner) = Mailbox::default();
        *slot.deadline.lock().unwrap_or_else(PoisonError::into_inner) = None;
        drop(owner);
        self.pipeline.wake();
        #[cfg(feature = "dev-log")]
        self.metrics.borrow_mut().flush(slot.id);
    }
}

pub(super) struct Dispatcher { pub pipeline: Arc<Pipeline>, thread: Option<JoinHandle<()>> }
impl Dispatcher {
    pub fn start(ids: impl Iterator<Item = MonitorId>) -> io::Result<Self> {
        Self::start_inner(ids, #[cfg(test)] TestHooks::default())
    }
    fn start_inner(ids: impl Iterator<Item = MonitorId>, #[cfg(test)] mut hooks: TestHooks) -> io::Result<Self> {
        let pipeline = Arc::new(Pipeline::new(ids));
        let owned = pipeline.clone();
        let thread = thread::Builder::new().name("recording-pipeline-dispatcher".into()).spawn(move || {
            let _ = owned.dispatcher.set(thread::current());
            #[cfg(test)]
            if let Some(gate) = hooks.before_dispatch.take() { gate.wait(); }
            let mut cursor = 0;
            while !owned.stopping.load(Ordering::Acquire) {
                let next = owned.dispatch(Instant::now(), &mut cursor);
                if owned.pending.bits() != 0 { continue; }
                if owned.stopping.load(Ordering::Acquire) { break; }
                #[cfg(test)]
                if let Some(gate) = hooks.before_wait.take() { gate.wait(); }
                match next {
                    Some(at) => thread::park_timeout(at.saturating_duration_since(Instant::now())),
                    None => thread::park(),
                }
            }
        })?;
        Ok(Self { pipeline, thread: Some(thread) })
    }
}
impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.pipeline.stopping.store(true, Ordering::Release);
        self.pipeline.wake();
        // Recording owner teardown, never dispatcher/callback/native worker code.
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestHooks { before_dispatch: Option<TestGate>, before_wait: Option<TestGate> }
#[cfg(test)]
struct TestGate { arrived: std::sync::mpsc::SyncSender<()>, resume: Arc<TestResume> }
#[cfg(test)]
#[derive(Default)]
struct TestResume { released: Mutex<bool>, changed: std::sync::Condvar }
#[cfg(test)]
impl TestResume {
    fn release(&self) {
        *self.released.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }
    fn wait(&self) {
        let released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.changed.wait_while(released, |released| !*released)
            .unwrap_or_else(PoisonError::into_inner));
    }
}
#[cfg(test)]
impl TestGate {
    fn wait(self) {
        // Never recv/park here: a channel wait can consume the production
        // dispatcher's unpark token. Windows Condvar uses a separate OS wait.
        let _ = self.arrived.try_send(());
        self.resume.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn event_router_wgc_bit_does_not_overlap_diagnostic_stamp() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        pipeline.notifier().publish(Event::Wgc);
        assert_eq!(pipeline.pending.bits(), Event::Control as u32 | Event::Wgc as u32);
        pipeline.dispatch(Instant::now(), &mut 0);
        assert_eq!(owner.ready_bits(), Event::Control as u32 | Event::Wgc as u32);
        owner.service();
        assert_eq!(pipeline.pending.bits(), 0);
    }
    #[test]
    fn event_router_coalesces_without_consuming_control() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1), MonitorId(2)].into_iter()));
        let first = pipeline.register(MonitorId(1)).unwrap();
        let second = pipeline.register(MonitorId(2)).unwrap();
        for _ in 0..100 { pipeline.notifier().publish(Event::Input); }
        pipeline.notifier().publish(Event::Control);
        let mut cursor = 0;
        pipeline.dispatch(Instant::now(), &mut cursor);
        assert_eq!(cursor, 1);
        for slot in &pipeline.slots {
            assert_eq!(slot.mailbox.lock().unwrap().bits, Event::Control as u32 | Event::Input as u32);
        }
        first.service(); second.service();
        pipeline.dispatch(Instant::now(), &mut cursor);
        assert_eq!(cursor, 0);
        assert!(pipeline.slots.iter().all(|slot| slot.mailbox.lock().unwrap().bits == 0));
    }
    #[test]
    fn event_router_deadline_is_absolute_replaced_and_fires_once() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        let now = Instant::now(); let due = now + Duration::from_secs(2);
        let mut cursor = 0;
        pipeline.dispatch(now, &mut cursor); owner.service();
        owner.deadline(Some(now + Duration::from_secs(1)));
        owner.deadline(Some(due));
        assert_eq!(pipeline.dispatch(now + Duration::from_secs(1), &mut cursor), Some(due));
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, 0);
        assert_eq!(pipeline.dispatch(due, &mut cursor), None);
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, DEADLINE);
        owner.service();
        pipeline.dispatch(due + Duration::from_secs(10), &mut cursor);
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, 0);
        owner.deadline(Some(due)); owner.deadline(None);
        assert_eq!(pipeline.dispatch(due, &mut cursor), None);
    }
    #[test]
    fn event_router_publication_after_drain_is_not_erased() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap(); let mut cursor = 0;
        pipeline.dispatch(Instant::now(), &mut cursor); owner.service();
        pipeline.notifier().publish(Event::Policy); // between drain and wait
        assert_ne!(pipeline.pending.bits(), 0);
        pipeline.dispatch(Instant::now(), &mut cursor);
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, Event::Policy as u32);
        drop(owner);
        assert!(pipeline.register(MonitorId(1)).is_ok());
        assert!(pipeline.register(MonitorId(99)).is_err());
    }
    struct ReleaseGate(Arc<TestResume>);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            // Declared after Dispatcher: unblock its test hook before join on unwind.
            self.0.release();
        }
    }
    fn gate() -> (TestGate, std::sync::mpsc::Receiver<()>, Arc<TestResume>) {
        let (arrived, wait) = std::sync::mpsc::sync_channel(1);
        let resume = Arc::new(TestResume::default());
        (TestGate { arrived, resume: resume.clone() }, wait, resume)
    }
    fn await_bits(owner: &Owner, required: u32) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let bits = owner.pipeline.slots[owner.index].mailbox.lock().unwrap().bits;
            if bits & required == required { break; }
            assert!(Instant::now() < deadline, "dispatcher did not route readiness");
            // Wait for notification or one absolute test-failure deadline; no interval polling.
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
    #[test]
    fn event_router_real_publish_between_drain_and_park() {
        let (hook, arrived, resume) = gate();
        let dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
            TestHooks { before_wait: Some(hook), ..Default::default() }).unwrap();
        let resume = ReleaseGate(resume);
        arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        let owner = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        dispatcher.pipeline.notifier().publish(Event::Policy);
        resume.0.release();
        await_bits(&owner, Event::Control as u32 | Event::Policy as u32);
        drop(owner); drop(dispatcher);
    }
    #[test]
    fn event_router_real_deadline_change_before_sleep_and_stop() {
        let (hook, arrived, resume) = gate();
        let dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
            TestHooks { before_wait: Some(hook), ..Default::default() }).unwrap();
        let resume = ReleaseGate(resume);
        arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        let owner = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        owner.deadline(Some(Instant::now() + Duration::from_secs(3600)));
        owner.deadline(Some(Instant::now()));
        resume.0.release();
        await_bits(&owner, DEADLINE);
        assert!(dispatcher.pipeline.slots[0].deadline.lock().unwrap().is_none());
        drop(owner); drop(dispatcher); // must wake an otherwise idle dispatcher
    }
    #[test]
    fn event_router_real_startup_and_reregistration() {
        let (hook, arrived, resume) = gate();
        let dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
            TestHooks { before_dispatch: Some(hook), ..Default::default() }).unwrap();
        let resume = ReleaseGate(resume);
        arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        let old = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        assert!(dispatcher.pipeline.register(MonitorId(1)).is_err());
        old.deadline(Some(Instant::now()));
        drop(old);
        let owner = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        dispatcher.pipeline.notifier().publish(Event::Input);
        resume.0.release();
        await_bits(&owner, Event::Control as u32 | Event::Input as u32);
        assert_eq!(dispatcher.pipeline.slots[0].mailbox.lock().unwrap().bits & DEADLINE, 0);
        drop(owner); drop(dispatcher);
    }

    #[test]
    fn event_router_gate_releases_before_join_on_test_panic() {
        let failed = std::panic::catch_unwind(|| {
            let (hook, arrived, resume) = gate();
            let _dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
                TestHooks { before_wait: Some(hook), ..Default::default() }).unwrap();
            let _release = ReleaseGate(resume);
            arrived.recv_timeout(Duration::from_secs(3)).unwrap();
            panic!("injected test failure before gate release");
        });
        assert!(failed.is_err()); // catch returns only after Dispatcher::drop joined
    }

}
