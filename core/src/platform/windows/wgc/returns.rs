//! A permit reserves its terminal mailbox cell before native acquisition.
//! Raw resources are released only by the return thread, including unwinding.
use std::{panic::{AssertUnwindSafe, catch_unwind}, sync::{Arc, Condvar, Mutex, OnceLock, PoisonError},
    thread::{self, JoinHandle, Thread}};
use super::super::{ProbeError, unavailable, pipeline};

const CAPACITY: usize = super::POOL_BUFFERS as usize;
struct Slot<T> { busy: bool, value: Option<T> }
struct State<T> { slots: [Slot<T>; CAPACITY], stopping: bool, failed: bool, fault: Option<ProbeError> }
pub(super) struct Mailbox<T> {
    state: Mutex<State<T>>, changed: Condvar,
    intake: OnceLock<Thread>, notify: pipeline::Notify, fault_handler: OnceLock<super::FaultHandler>,
}
impl<T> Mailbox<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn set_fault_handler(&self, handler: super::FaultHandler) { let _ = self.fault_handler.set(handler); }
    pub fn set_intake(&self) { let _ = self.intake.set(thread::current()); }
    fn wake(&self) {
        self.changed.notify_all();
        if let Some(thread) = self.intake.get() { thread.unpark(); }
        self.notify.publish(pipeline::Event::Wgc);
    }
    pub fn reserve(self: &Arc<Self>) -> Option<Permit<T>> {
        let mut state = self.lock();
        if state.stopping || state.failed { return None; }
        let index = state.slots.iter().position(|slot| !slot.busy)?;
        state.slots[index].busy = true;
        Some(Permit { mailbox: self.clone(), index, armed: true })
    }
    pub fn failed(&self) -> bool { self.lock().failed }
    pub fn fault(&self, error: ProbeError) {
        let mut state = self.lock();
        let first = !state.failed;
        state.failed = true;
        drop(state);
        if first {
            if let Some(handler) = self.fault_handler.get() {
                let _ = catch_unwind(AssertUnwindSafe(|| handler(&error)));
            }
            state = self.lock();
            if state.fault.is_none() { state.fault = Some(error); }
            drop(state);
        }
        self.wake();
    }
    pub fn drain(&self) {
        let state = self.lock();
        drop(self.changed.wait_while(state, |state| state.slots.iter().any(|slot| slot.busy))
            .unwrap_or_else(PoisonError::into_inner));
    }
    fn release(&self, index: usize) {
        self.lock().slots[index].busy = false;
        self.wake();
    }
}

/// Native payload and test resources use the same return ownership shell.
pub(super) trait Record {
    fn queued(&mut self) {}
    #[cfg(feature = "dev-log")]
    fn trace(&self) -> Option<(u32, u64, u64, u64)> { None }
}
pub(super) struct Permit<T> { mailbox: Arc<Mailbox<T>>, index: usize, armed: bool }
impl<T> Permit<T> {
    pub fn attach(self, value: T) -> Lease<T> where T: Record { Lease { permit: Some(self), value: Some(value) } }
}
impl<T> Drop for Permit<T> {
    fn drop(&mut self) {
        if self.armed { self.mailbox.release(self.index); }
    }
}
/// Move-only: the only producer for its reserved terminal slot.
pub(super) struct Lease<T: Record> { permit: Option<Permit<T>>, value: Option<T> }
impl<T: Record> Lease<T> {
    pub fn value(&self) -> &T { self.value.as_ref().expect("live return lease") }
    pub fn value_mut(&mut self) -> &mut T { self.value.as_mut().expect("live return lease") }
}
impl<T: Record> Drop for Lease<T> {
    fn drop(&mut self) {
        if let (Some(mut permit), Some(mut value)) = (self.permit.take(), self.value.take()) {
            value.queued();
            // No send failure/Full path: unique permit owns this exact empty cell.
            permit.mailbox.lock().slots[permit.index].value = Some(value);
            permit.armed = false;
            permit.mailbox.wake();
        }
    }
}

pub(super) struct Executor<T> { pub mailbox: Arc<Mailbox<T>>, thread: Option<JoinHandle<()>> }
impl<T: Record + Send + 'static> Executor<T> {
    pub fn start(notify: pipeline::Notify,
        mut close: impl FnMut(&T, &mut bool, bool) -> Result<(), ProbeError> + Send + 'static,
    ) -> Result<Self, ProbeError> {
        let mailbox = Arc::new(Mailbox {
            state: Mutex::new(State { slots: std::array::from_fn(|_| Slot { busy: false, value: None }),
                stopping: false, failed: false, fault: None }), changed: Condvar::new(), intake: OnceLock::new(), notify, fault_handler: OnceLock::new(),
        });
        let shared = mailbox.clone();
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let thread = thread::Builder::new().name("wgc-return".into()).spawn(move || {
            let apartment = super::super::com_apartment();
            match apartment {
                Err(error) => { let _ = ready.send(Err(error)); return; }
                Ok(_apartment) => {
                    if ready.send(Ok(())).is_err() { return; }
                    #[cfg(feature = "dev-log")]
                    let mut timings = ReleaseTimings::default();
                    loop {
                        let (index, value) = {
                            let mut state = shared.lock();
                            loop {
                                if let Some(index) = state.slots.iter().position(|slot| slot.value.is_some()) {
                                    break (index, state.slots[index].value.take().expect("ready return cell"));
                                }
                                if state.stopping && state.slots.iter().all(|slot| !slot.busy) { return; }
                                state = shared.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
                            }
                        };
                        // `value` and `entered` outlive the fallible job. Never
                        // destroy/requeue them from the panic handler's stack.
                        let mut entered = false;
                        let result = catch_unwind(AssertUnwindSafe(|| close(&value, &mut entered, shared.failed())));
                        match result {
                            Ok(Ok(())) => {},
                            Ok(Err(error)) => shared.fault(error),
                            Err(_) => {
                                shared.fault(unavailable("The WGC return handler unwound"));
                                if !entered {
                                    let cleanup = catch_unwind(AssertUnwindSafe(|| close(&value, &mut entered, true)));
                                    if let Ok(Err(error)) = cleanup { shared.fault(error); }
                                }
                            }
                        }
                        #[cfg(feature = "dev-log")]
                        let trace = value.trace();
                        #[cfg(feature = "dev-log")]
                        let release_start = std::time::Instant::now();
                        drop(value); // final native interface release on THIS thread
                        #[cfg(feature = "dev-log")]
                        let release_us = release_start.elapsed().as_micros();
                        #[cfg(feature = "dev-log")]
                        let permit_start = std::time::Instant::now();
                        shared.release(index); // capacity only after final release
                        #[cfg(feature = "dev-log")]
                        timings.observe(trace, release_us, permit_start.elapsed().as_micros());
                    }
                }
            }
        }).map_err(|_| unavailable("Start the WGC return executor"))?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self { mailbox, thread: Some(thread) }),
            Ok(Err(error)) => { let _ = thread.join(); Err(error) },
            Err(_) => { let _ = thread.join(); Err(unavailable("The WGC return executor did not start")) },
        }
    }
}
impl<T> Drop for Executor<T> {
    fn drop(&mut self) {
        self.mailbox.lock().stopping = true;
        self.mailbox.wake();
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::{mpsc, atomic::{AtomicUsize, Ordering}}, time::Duration};
    struct Resource { released: mpsc::SyncSender<thread::ThreadId> }
    impl Record for Resource {}
    impl Drop for Resource { fn drop(&mut self) { let _ = self.released.try_send(thread::current().id()); } }
    #[derive(Default)]
    struct Gate { open: Mutex<bool>, changed: Condvar }
    impl Gate {
        fn wait(&self) {
            let guard = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            drop(self.changed.wait_while(guard, |open| !*open).unwrap_or_else(PoisonError::into_inner));
        }
        fn release(&self) {
            *self.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
            self.changed.notify_all();
        }
    }
    struct Release(Arc<Gate>);
    impl Drop for Release { fn drop(&mut self) { self.0.release(); } }

    #[test]
    fn e3_return_close_gate_isolates_dispatch_and_independent_work() {
<<<<<<< HEAD
        gated_close(|| {
            let (done, progress) = mpsc::sync_channel(1);
            let independent = thread::spawn(move || { done.send(()).unwrap(); });
            progress.recv_timeout(Duration::from_secs(3)).unwrap();
            independent.join().unwrap();
        });
    }
    #[test]
    #[ignore = "manual E5 real production GPU owner progresses while the return Close is gated"]
    fn e5_return_close_gate_services_real_gpu() {
        gated_close(super::super::super::gpu_completion::tests::e4_production_completion_slots_and_pixels);
    }
    fn gated_close(independent_work: impl FnOnce()) {
=======
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
        let dispatcher = pipeline::Dispatcher::start([crate::protocol::MonitorId(1)].into_iter())
            .unwrap_or_else(|e| panic!("{e}"));
        let owner = dispatcher.pipeline.register(crate::protocol::MonitorId(1)).unwrap();
        let gate = Arc::new(Gate::default());
        let waiting = gate.clone();
        let (entered, observed) = mpsc::sync_channel(1);
        let executor = Executor::start(dispatcher.pipeline.notifier(), move |_: &Resource, started, _| {
            *started = true;
            entered.send(thread::current().id()).unwrap();
            waiting.wait();
            Ok(())
        }).unwrap_or_else(|e| panic!("{e}"));
        let _release = Release(gate.clone()); // release even on assertion unwind before join
        let (released, drops) = mpsc::sync_channel(3);
        let first = executor.mailbox.reserve().unwrap().attach(Resource { released });
        drop(first);
        let return_thread = observed.recv_timeout(Duration::from_secs(3)).unwrap();
        let second = executor.mailbox.reserve().unwrap();
        let third = executor.mailbox.reserve().unwrap();
        assert!(executor.mailbox.reserve().is_none(), "active Close still consumes its permit");
<<<<<<< HEAD
        independent_work();
        assert!(!*gate.open.lock().unwrap(), "GPU work must finish before Close is released");
=======
        let (done, progress) = mpsc::sync_channel(1);
        let independent = thread::spawn(move || { done.send(()).unwrap(); });
        progress.recv_timeout(Duration::from_secs(3)).unwrap();
        independent.join().unwrap();
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
        // Router progress is checked while Close is still gated. This is a fake
        // driver isolation test, not a claim about native device serialization.
        dispatcher.pipeline.notifier().publish(pipeline::Event::Policy);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while owner.ready_bits() & pipeline::Event::Policy as u32 == 0 {
            assert!(std::time::Instant::now() < deadline, "dispatcher blocked behind Close");
            thread::park_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
        }
        assert!(drops.try_recv().is_err());
        drop(second); drop(third);
        gate.release();
        assert_eq!(drops.recv_timeout(Duration::from_secs(3)).unwrap(), return_thread);
        executor.mailbox.drain();
        assert!(executor.mailbox.reserve().is_some());
    }
    fn unwind_case(after_entered: bool) {
        let closes = Arc::new(AtomicUsize::new(0));
        let counted = closes.clone();
        let (released, drops) = mpsc::sync_channel(3);
        let executor = Executor::start(pipeline::Notify::default(), move |_: &Resource, entered, terminal| {
            if !terminal && !after_entered { panic!("injected before Close"); }
            *entered = true;
            counted.fetch_add(1, Ordering::SeqCst);
            if !terminal && after_entered { panic!("injected after Close entered"); }
            Ok(())
        }).unwrap_or_else(|e| panic!("{e}"));
        let main = thread::current().id();
        drop(executor.mailbox.reserve().unwrap().attach(Resource { released }));
        let thread = drops.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_ne!(thread, main);
        executor.mailbox.drain();
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert!(executor.mailbox.failed());
        assert!(executor.mailbox.reserve().is_none());
    }
    #[test] fn e3_return_unwind_before_close_cleans_on_same_owner() { unwind_case(false); }
    #[test] fn e3_return_unwind_after_close_never_retries() { unwind_case(true); }
    #[test]
    fn e3_producer_unwind_returns_reserved_payload() {
        let (released, drops) = mpsc::sync_channel(3);
        let executor = Executor::start(pipeline::Notify::default(), |_: &Resource, entered, _| {
            *entered = true; Ok(())
        }).unwrap_or_else(|e| panic!("{e}"));
        let lease = executor.mailbox.reserve().unwrap().attach(Resource { released });
        let result = catch_unwind(AssertUnwindSafe(|| { let _lease = lease; panic!("producer unwind"); }));
        assert!(result.is_err());
        assert_ne!(drops.recv_timeout(Duration::from_secs(3)).unwrap(), thread::current().id());
        executor.mailbox.drain();
        assert!(!executor.mailbox.failed());
    }
    #[test]
    fn e3_error_drains_all_reserved_slots_and_retires_admission() {
        let (released, drops) = mpsc::sync_channel(3);
        let count = Arc::new(AtomicUsize::new(0)); let counted = count.clone();
        let executor = Executor::start(pipeline::Notify::default(), move |_: &Resource, entered, _| {
            *entered = true; counted.fetch_add(1, Ordering::SeqCst);
            Err(unavailable("injected Close HRESULT failure"))
        }).unwrap_or_else(|e| panic!("{e}"));
        let leases: Vec<_> = (0..CAPACITY).map(|_| executor.mailbox.reserve().unwrap()
            .attach(Resource { released: released.clone() })).collect();
        assert!(executor.mailbox.reserve().is_none());
        drop(leases);
        let first = drops.recv_timeout(Duration::from_secs(3)).unwrap();
        for _ in 1..CAPACITY { assert_eq!(drops.recv_timeout(Duration::from_secs(3)).unwrap(), first); }
        executor.mailbox.drain();
        assert_eq!(count.load(Ordering::SeqCst), CAPACITY);
        assert!(executor.mailbox.failed());
        assert!(executor.mailbox.reserve().is_none());
    }
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct ReleaseTimings {
    count: u64, release_max: u128, permit_max: u128,
    sample: Option<((u32, u64, u64, u64), u128, u128)>, last: Option<std::time::Instant>,
}
#[cfg(feature = "dev-log")]
impl ReleaseTimings {
    fn observe(&mut self, trace: Option<(u32, u64, u64, u64)>, release: u128, permit: u128) {
        self.count += 1;
        if self.sample.is_none() || release >= self.release_max {
            self.sample = trace.map(|trace| (trace, release, permit));
        }
        self.release_max = self.release_max.max(release); self.permit_max = self.permit_max.max(permit);
        if self.last.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(1)) { self.flush(); }
    }
    fn flush(&mut self) {
        if self.count == 0 { return; }
        crate::devlog::devlog!("wgc_release", "count={} interface_release_max_us={} capacity_return_max_us={} release_sample={:?}",
            self.count, self.release_max, self.permit_max, self.sample);
        self.count = 0; self.release_max = 0; self.permit_max = 0; self.sample = None;
        self.last = Some(std::time::Instant::now());
    }
}
#[cfg(feature = "dev-log")]
impl Drop for ReleaseTimings { fn drop(&mut self) { self.flush(); } }
