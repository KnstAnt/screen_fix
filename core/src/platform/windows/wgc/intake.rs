//! WGC calls stay on intake; Close and final frame release stay on return.
use super::*;
use std::{panic::{AssertUnwindSafe, catch_unwind}, sync::{Mutex, OnceLock, PoisonError,
    atomic::AtomicU64, mpsc}, thread::{JoinHandle, Thread}};
use crate::protocol::MonitorId;
use super::super::pipeline;

pub(super) struct Signals {
    pub(super) closed: Arc<AtomicBool>,
    revision: AtomicU64, owner: OnceLock<Thread>, notify: pipeline::Notify,
}
impl Signals {
    pub fn new(notify: pipeline::Notify) -> Arc<Self> {
        Arc::new(Self { closed: Arc::new(AtomicBool::new(false)), revision: AtomicU64::new(1), owner: OnceLock::new(), notify })
    }
    fn register(&self) { let _ = self.owner.set(thread::current()); }
    pub fn arrival(&self) {
        self.revision.fetch_add(1, Ordering::Release);
        self.wake();
    }
    fn wake(&self) {
        if let Some(owner) = self.owner.get() { owner.unpark(); }
        self.notify.publish(pipeline::Event::Wgc);
    }
}
struct Payload {
    frame: Direct3D11CaptureFrame, received: QpcTick, source: i64, size: SizeInt32,
    generation: u64, request: u64,
    #[cfg(feature = "dev-log")] lease: u64,
    #[cfg(feature = "dev-log")] monitor: MonitorId,
    #[cfg(feature = "dev-log")] acquired: Instant,
    #[cfg(feature = "dev-log")] metadata_ready: bool,
    #[cfg(feature = "dev-log")] returned: Option<Instant>,
    #[cfg(feature = "dev-log")] forwarded: Option<Instant>,
    #[cfg(feature = "dev-log")] serviced: Option<Instant>,
}
/// Source aliases cannot outlive this move-only lease's scoped copy call.
pub(in crate::platform::windows) struct BorrowedFrame { lease: returns::Lease<Payload> }
impl BorrowedFrame {
    fn mark_forwarded(&mut self) {
        #[cfg(feature = "dev-log")]
        { self.lease.value_mut().forwarded = Some(Instant::now()); }
    }
    fn mark_serviced(&mut self) {
        #[cfg(feature = "dev-log")]
        { self.lease.value_mut().serviced = Some(Instant::now()); }
    }
    pub fn content_size(&self) -> SizeInt32 { self.lease.value().size }
    pub fn received(&self) -> QpcTick { self.lease.value().received }
    pub fn source_100ns(&self) -> Result<i64, ProbeError> { Ok(self.lease.value().source) }
    pub fn with_texture<T>(&self, expected: SizeInt32, format: DXGI_FORMAT,
        copy: impl FnOnce(&ID3D11Texture2D) -> Result<T, ProbeError>,
    ) -> Result<Option<T>, ProbeError> {
        if self.content_size() != expected { return Ok(None); }
        super::with_texture(&self.lease.value().frame, expected, format, copy)
    }
    /// A handoff, not a synchronous Close acknowledgement. Late failure faults intake.
    pub fn return_ready(self) { drop(self); }
}
impl returns::Record for Payload {
    fn queued(&mut self) {
        #[cfg(feature = "dev-log")]
        { self.returned = Some(Instant::now()); }
    }
    #[cfg(feature = "dev-log")]
    fn trace(&self) -> Option<(u32, u64, u64, u64)> {
        Some((self.monitor.0, self.generation, self.request, self.lease))
    }
}

type Configured = (CaptureColor, Option<i32>);
enum Command { Reconfigure(SizeInt32, bool, bool, mpsc::SyncSender<Result<Configured, ProbeError>>) }
/// All request/completion transitions occur under the same Shared mutex.
struct Requests<T> { sequence: u64, pending: Option<u64>, completed: Option<T>,
    #[cfg(feature = "dev-log")] issued: Option<Instant>,
}
impl<T> Requests<T> {
    fn new() -> Self { Self { sequence: 0, pending: None, completed: None, #[cfg(feature = "dev-log")] issued: None } }
    fn request(&mut self) -> Result<bool, ProbeError> {
        if self.pending.is_some() { return Ok(false); }
        self.sequence = self.sequence.checked_add(1).ok_or_else(|| unavailable("The WGC request id overflowed"))?;
        self.pending = Some(self.sequence);
        #[cfg(feature = "dev-log")]
        { self.issued = Some(Instant::now()); }
        Ok(true)
    }
    fn work(&self) -> Option<u64> { self.pending.filter(|_| self.completed.is_none()) }
    fn complete(&mut self, id: u64, value: T) -> Result<(), T> {
        if self.pending != Some(id) || self.completed.is_some() { return Err(value); }
        self.completed = Some(value); Ok(())
    }
    fn take(&mut self) -> Option<T> {
        let result = self.completed.take();
        if result.is_some() { self.pending = None; }
        result
    }
    fn cancel(&mut self) -> Option<T> { self.pending = None; self.completed.take() }
}
struct Shared {
    signals: Arc<Signals>, stop: AtomicBool,
    requests: Mutex<Requests<BorrowedFrame>>,
    error: Mutex<Option<ProbeError>>, generation: AtomicU64, fault_handler: Option<FaultHandler>,
}
impl Shared {
    fn fault(&self, error: ProbeError) {
        self.stop.store(true, Ordering::Release);
        if let Some(handler) = &self.fault_handler {
            let _ = catch_unwind(AssertUnwindSafe(|| handler(&error)));
        }
        let mut fault = self.error.lock().unwrap_or_else(PoisonError::into_inner);
        if fault.is_none() { *fault = Some(error); }
        drop(fault); self.signals.wake();
    }
    fn take_error(&self) -> Result<(), ProbeError> {
        match self.error.lock().unwrap_or_else(PoisonError::into_inner).take() {
            Some(error) => Err(error), None => Ok(()),
        }
    }
    fn discard(&self) {
        let old = self.requests.lock().unwrap_or_else(PoisonError::into_inner).cancel();
        drop(old);
    }
}

pub(in crate::platform::windows) struct Capture {
    shared: Arc<Shared>, command: pipeline::channel::Sender<Command>, thread: Option<JoinHandle<()>>,
    pub size: SizeInt32, pub border_visible: bool,
}
impl Capture {
    pub fn start(item: GraphicsCaptureItem, device: ID3D11Device, size: SizeInt32,
        hdr: bool, white_known: bool, borderless: bool, monitor: MonitorId, generation: u64, notify: pipeline::Notify, fault_handler: Option<FaultHandler>,
    ) -> Result<(Self, CaptureColor, Option<i32>), ProbeError> {
        let (command, mut commands) = pipeline::channel::channel(Default::default());
        let shared = Arc::new(Shared {
            signals: Signals::new(notify.clone()), stop: AtomicBool::new(false),
            requests: Mutex::new(Requests::new()),
            error: Mutex::new(None), generation: AtomicU64::new(generation), fault_handler,
        });
        let owned = shared.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new().name("wgc-intake".into()).spawn(move || {
            #[cfg(feature = "dev-log")]
            let _diagnostics = super::super::gpu_diagnostics::Owner;
            owned.signals.register();
            let startup = (|| {
                let apartment = super::super::com_apartment()?;
                #[cfg(feature = "dev-log")]
                let mut metrics = ReturnMetrics::default();
                let returns = returns::Executor::start(notify, move |payload: &Payload, entered, _terminal| {
                    #[cfg(feature = "dev-log")]
                    let begin = Instant::now();
                    *entered = true;
                    let result = stage(payload.frame.Close(), "Return the borrowed frame to WGC");
                    #[cfg(feature = "dev-log")]
                    metrics.observe(payload, begin, result.is_err());
                    result
                })?;
                returns.mailbox.set_intake();
                if let Some(handler) = &owned.fault_handler { returns.mailbox.set_fault_handler(handler.clone()); }
                let (native, color, fallback) = with_color_fallback(hdr, white_known, |format|
                    NativeCapture::start(item.clone(), &device, size, format, borderless, owned.signals.clone()))?;
                Ok::<_, ProbeError>((apartment, returns, native, color, fallback))
            })();
            let (_apartment, returns, mut native, color, fallback) = match startup {
                Ok(value) => value,
                Err(error) => { let _ = ready.send(Err(error)); return; }
            };
            if ready.send(Ok((color, fallback, native.border_visible))).is_err() {
                let _ = native.close(); return;
            }
            let result = catch_unwind(AssertUnwindSafe(|| run(&owned, &mut commands, &mut native, &returns.mailbox, monitor)));
            match result {
                Ok(Ok(())) => {}, Ok(Err(error)) => owned.fault(error),
                Err(_) => owned.fault(unavailable("The WGC intake handler unwound")),
            }
            // Outer shell owns native pool and return executor throughout unwinding.
            // Callbacks reference only Arc Signals; no callback can own a frame.
            owned.stop.store(true, Ordering::Release);
            owned.discard();
            drop(commands);
            returns.mailbox.drain();
            if let Err(error) = native.close() { owned.fault(error); }
            if returns.mailbox.failed() { owned.fault(unavailable("The WGC return executor failed")); }
            owned.signals.wake();
            // returns joins before COM apartment is dropped.
        }).map_err(|_| unavailable("Start the WGC intake executor"))?;
        match started.recv() {
            Ok(Ok((color, fallback, border_visible))) => Ok((Self { shared, command, thread: Some(thread), size, border_visible }, color, fallback)),
            Ok(Err(error)) => { let _ = thread.join(); Err(error) },
            Err(_) => { let _ = thread.join(); Err(unavailable("The WGC intake executor did not start")) },
        }
    }
    pub fn item_closed(&self) -> bool { self.shared.signals.closed.load(Ordering::Acquire) }
    pub fn newest(&self) -> Result<Option<BorrowedFrame>, ProbeError> {
        self.shared.take_error()?;
        if self.shared.stop.load(Ordering::Acquire) { return Err(unavailable("The WGC intake executor stopped")); }
        let mut requests = self.shared.requests.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut frame) = requests.take() {
            if frame.lease.value().generation != self.shared.generation.load(Ordering::Acquire)
                || frame.lease.value().request != requests.sequence
            { return Err(unavailable("The WGC completion belongs to another request/generation")); }
            frame.mark_serviced();
            return Ok(Some(frame));
        }
        let started = requests.request()?;
        drop(requests);
        if started { self.shared.signals.wake(); }
        Ok(None)
    }
    pub fn cancel(&self) {
        self.shared.discard();
        self.shared.signals.wake();
    }
    pub fn reconfigure(&mut self, size: SizeInt32, hdr: bool, white_known: bool) -> Result<Configured, ProbeError> {
        self.shared.take_error()?;
        if self.shared.stop.load(Ordering::Acquire) { return Err(unavailable("The WGC intake executor stopped")); }
        let (reply, receive) = mpsc::sync_channel(1);
        // The exclusive call waits for its own reply; only one request can be outstanding.
        self.command.send(Command::Reconfigure(size, hdr, white_known, reply));
        self.shared.signals.wake();
        let result = receive.recv().map_err(|_| unavailable("The WGC reconfiguration reply disconnected"))??;
        self.size = size;
        Ok(result)
    }
    fn finish(&mut self) -> Result<(), ProbeError> {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.signals.wake();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() { return Err(unavailable("The WGC intake executor unwound")); }
        }
        self.shared.take_error()
    }
    pub fn close(mut self) -> Result<(), ProbeError> { self.finish() }
}
impl Drop for Capture { fn drop(&mut self) { let _ = self.finish(); } }

fn run(shared: &Shared, commands: &mut pipeline::channel::Receiver<Command>, native: &mut NativeCapture, returns: &Arc<returns::Mailbox<Payload>>, _monitor: MonitorId) -> Result<(), ProbeError> {
    let mut generation = shared.generation.load(Ordering::Acquire);
    let mut lease_id = 0u64;
    let mut empty_revision = 0u64;
    #[cfg(feature = "dev-log")]
    let mut timings = IntakeTimings::default();
    loop {
        if shared.stop.load(Ordering::Acquire) { return Ok(()); }
        if returns.failed() { return Err(unavailable("The WGC return executor failed")); }
        if let Ok(Command::Reconfigure(size, hdr, white_known, reply)) = commands.try_recv() {
            shared.discard();
            returns.drain();
            if returns.failed() { return Err(unavailable("The WGC return executor failed during reconfiguration")); }
            let result = native.reconfigure(size, hdr, white_known);
            let failed = result.is_err();
            if !failed {
                generation = generation.checked_add(1).ok_or_else(|| unavailable("The WGC generation overflowed"))?;
                shared.generation.store(generation, Ordering::Release);
            }
            let _ = reply.send(result);
            if failed { return Err(unavailable("The WGC pool reconfiguration failed")); }
            empty_revision = shared.signals.revision.load(Ordering::Acquire).wrapping_sub(1);
            continue;
        }
        let revision = shared.signals.revision.load(Ordering::Acquire);
        let requests = shared.requests.lock().unwrap_or_else(PoisonError::into_inner);
        let request = requests.work();
        #[cfg(feature = "dev-log")]
        let issued = requests.issued;
        drop(requests);
        if let Some(request) = request.filter(|_| revision != empty_revision) {
            #[cfg(feature = "dev-log")]
            let work_started = Instant::now();
            #[cfg(feature = "dev-log")]
            let first_lease = lease_id;
            let mut newest = None;
            for _ in 0..POOL_BUFFERS {
                if shared.stop.load(Ordering::Acquire)
                    || shared.requests.lock().unwrap_or_else(PoisonError::into_inner).work() != Some(request)
                { break; }
                let Some(permit) = returns.reserve() else { break; };
                let before = shared.signals.revision.load(Ordering::Acquire);
                let next = {
                    #[cfg(feature = "dev-log")]
                    let _cpu = super::super::gpu_diagnostics::Cpu::new("wgc_try_next");
                    native.pool.TryGetNextFrame()
                };
                let frame = match next {
                    Ok(frame) => frame,
                    Err(error) if error.code().is_ok() => { empty_revision = before; break; },
                    Err(error) => return stage(Err(error), "Get the next WGC frame"),
                };
                let mut lease = permit.attach(Payload { frame, received: QpcTick(0), source: 0, size: SizeInt32::default(),
                    generation, request,
                    #[cfg(feature = "dev-log")] lease: lease_id,
                    #[cfg(feature = "dev-log")] monitor: _monitor,
                    #[cfg(feature = "dev-log")] acquired: Instant::now(),
                    #[cfg(feature = "dev-log")] metadata_ready: false,
                    #[cfg(feature = "dev-log")] returned: None,
                    #[cfg(feature = "dev-log")] forwarded: None,
                    #[cfg(feature = "dev-log")] serviced: None,
                });
                lease.value_mut().received = clock::qpc()?;
                let source = stage(lease.value().frame.SystemRelativeTime(), "Read the WGC source timestamp")?.Duration;
                lease.value_mut().source = source;
                let size = stage(lease.value().frame.ContentSize(), "Read the WGC frame bounds")?;
                lease.value_mut().size = size;
                #[cfg(feature = "dev-log")]
                { lease.value_mut().metadata_ready = true; }
                lease_id = lease_id.checked_add(1).ok_or_else(|| unavailable("The WGC lease id overflowed"))?;
                drop(newest.replace(BorrowedFrame { lease }));
            }
            if let Some(mut frame) = newest {
                frame.mark_forwarded();
                let result = shared.requests.lock().unwrap_or_else(PoisonError::into_inner).complete(request, frame);
                match result {
                    Ok(()) => shared.signals.notify.publish(pipeline::Event::Wgc),
                    Err(stale) => drop(stale), // cancellation raced an in-flight native dequeue
                }
            }
            #[cfg(feature = "dev-log")]
            timings.observe(_monitor, generation, request, issued, work_started, lease_id - first_lease);
        }
        #[cfg(feature = "dev-log")]
        super::super::gpu_diagnostics::poll();
        // No blocking channel receive between authoritative checks and
        // park: only the intake's retained unpark token is consumed here.
        thread::park();
    }
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct ReturnMetrics {
    count: u64, failures: u64, close_max: u128, queue_max: u128,
    handoff_max: u128, held_max: u128, last: Option<Instant>,
    sample: Option<(u32, u64, u64, u64, Option<i64>, Option<i64>, u128, u128)>,
}
#[cfg(feature = "dev-log")]
impl ReturnMetrics {
    fn observe(&mut self, payload: &Payload, begin: Instant, failed: bool) {
        let close = begin.elapsed().as_micros();
        let queue = begin.saturating_duration_since(payload.returned.unwrap_or(begin)).as_micros();
        let handoff = payload.forwarded.zip(payload.serviced)
            .map_or(0, |(from, to)| to.saturating_duration_since(from).as_micros());
        let held = payload.returned.unwrap_or(begin).saturating_duration_since(payload.acquired).as_micros();
        self.count += 1; self.failures += u64::from(failed);
        if self.sample.is_none() || close >= self.close_max {
            self.sample = Some((payload.monitor.0, payload.generation, payload.request, payload.lease,
                payload.metadata_ready.then_some(payload.source), payload.metadata_ready.then_some(payload.received.0), close, queue));
        }
        self.close_max = self.close_max.max(close); self.queue_max = self.queue_max.max(queue);
        self.handoff_max = self.handoff_max.max(handoff); self.held_max = self.held_max.max(held);
        if self.last.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) { self.flush(); }
    }
    fn flush(&mut self) {
        if self.count == 0 { return; }
        crate::devlog::devlog!("wgc_return", "count={} failures={} handoff_max_us={} held_max_us={} return_queue_max_us={} close_max_us={} close_sample={:?}",
            self.count, self.failures, self.handoff_max, self.held_max, self.queue_max, self.close_max, self.sample);
        self.count = 0; self.failures = 0; self.close_max = 0; self.queue_max = 0;
        self.handoff_max = 0; self.held_max = 0; self.sample = None; self.last = Some(Instant::now());
    }
}
#[cfg(feature = "dev-log")]
impl Drop for ReturnMetrics { fn drop(&mut self) { self.flush(); } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn e3_request_completion_cannot_restart_acquisition() {
        let mut requests = Requests::new();
        assert!(requests.request().unwrap_or_else(|e| panic!("{e}")));
        let id = requests.work().unwrap();
        assert!(!requests.request().unwrap_or_else(|e| panic!("{e}")));
        requests.complete(id, 17).unwrap();
        assert_eq!(requests.work(), None);
        assert_eq!(requests.take(), Some(17));
        assert_eq!(requests.work(), None);
        assert!(requests.complete(id, 18).is_err());
        assert!(requests.request().unwrap_or_else(|e| panic!("{e}")));
        assert_ne!(requests.work(), Some(id));
    }
    #[test]
    fn e3_pause_cancels_pending_and_late_completion_before_resume() {
        let mut requests = Requests::new();
        requests.request().unwrap_or_else(|e| panic!("{e}"));
        let old = requests.work().unwrap();
        assert_eq!(requests.cancel(), None::<i32>);
        assert_eq!(requests.work(), None);
        assert_eq!(requests.complete(old, 1), Err(1));
        requests.request().unwrap_or_else(|e| panic!("{e}"));
        let resumed = requests.work().unwrap();
        assert_ne!(resumed, old);
        assert_eq!(requests.complete(old, 2), Err(2));
        requests.complete(resumed, 3).unwrap();
        assert_eq!(requests.cancel(), Some(3));
        assert_eq!(requests.take(), None);
    }
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct IntakeTimings {
    batches: u64, frames: u64, request_wait_max: u128, work_max: u128,
    sample: Option<(u32, u64, u64, u128, u128)>, last: Option<Instant>,
}
#[cfg(feature = "dev-log")]
impl IntakeTimings {
    fn observe(&mut self, monitor: MonitorId, generation: u64, request: u64,
        issued: Option<Instant>, started: Instant, frames: u64) {
        let wait = issued.map_or(0, |at| started.saturating_duration_since(at).as_micros());
        let work = started.elapsed().as_micros();
        self.batches += 1; self.frames += frames;
        if self.sample.is_none() || work >= self.work_max {
            self.sample = Some((monitor.0, generation, request, wait, work));
        }
        self.request_wait_max = self.request_wait_max.max(wait); self.work_max = self.work_max.max(work);
        if self.last.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) { self.flush(); }
    }
    fn flush(&mut self) {
        if self.batches == 0 { return; }
        crate::devlog::devlog!("wgc_intake", "batches={} acquired={} request_wait_max_us={} work_max_us={} work_sample={:?}",
            self.batches, self.frames, self.request_wait_max, self.work_max, self.sample);
        self.batches = 0; self.frames = 0; self.request_wait_max = 0; self.work_max = 0;
        self.sample = None; self.last = Some(Instant::now());
    }
}
#[cfg(feature = "dev-log")]
impl Drop for IntakeTimings { fn drop(&mut self) { self.flush(); } }
