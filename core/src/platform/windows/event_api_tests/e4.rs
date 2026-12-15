//! E4 entry probe only. No production wait/poll path is changed here.
use std::{ffi::c_void, marker::PhantomData, sync::{Arc, atomic::{AtomicU32, AtomicU64, Ordering}},
    time::{Duration, Instant}};
use windows::{core::{HRESULT, Interface}, Win32::{Graphics::{Direct3D11::*,
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM}, System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, PTP_CALLBACK_INSTANCE, PTP_WAIT,
    SetThreadpoolWait, WaitForThreadpoolWaitCallbacks,
}}};
use windows_sys::Win32::{Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{ResetEvent, SetEvent, WaitForSingleObject}};
use super::{Event, ProbeGuard};
use super::super::pipeline::{Dispatcher, Event as Reason, Notify, Owner};

// A deliberately blocked callback is confined to this manual lifetime test.
struct Gate { entered: Event, release: Event, wait_result: AtomicU32 }
impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self { entered: Event::new(), release: Event::new(), wait_result: AtomicU32::new(u32::MAX) })
    }
}
struct ReleaseGate(Arc<Gate>);
impl Drop for ReleaseGate {
    fn drop(&mut self) { unsafe { SetEvent(self.0.release.handle().0); } }
}

struct Callback {
    generation: u64,
    observed_generation: AtomicU64,
    calls: AtomicU32,
    wait_result: AtomicU32,
    observed_us: AtomicU64,
    start: Instant,
    done: Event,
    notify: Notify,
    gate: Option<Arc<Gate>>,
}
unsafe extern "system" fn ready(
    _: PTP_CALLBACK_INSTANCE, context: *mut c_void, _: PTP_WAIT, wait_result: u32,
) {
    // Box address is stable until the owner's explicit callback drain completes.
    // Never assert, unwrap, log or unwind across this system callback boundary.
    let state = unsafe { &*context.cast::<Callback>() };
    if let Some(gate) = &state.gate {
        unsafe { SetEvent(gate.entered.handle().0); }
        let result = unsafe { WaitForSingleObject(gate.release.handle().0, 5_000) };
        gate.wait_result.store(result, Ordering::Release);
    }
    state.wait_result.store(wait_result, Ordering::Relaxed);
    state.observed_us.store(state.start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64, Ordering::Relaxed);
    state.observed_generation.store(state.generation, Ordering::Relaxed);
    state.calls.fetch_add(1, Ordering::Release);
    // Reuse a connected reason solely to exercise the real E2 callback->router path.
    // Production E4 will add its own GPU reason; this probe does not alter that mask.
    state.notify.publish(Reason::Video);
    unsafe { SetEvent(state.done.handle().0); }
}

struct Wait<'a> {
    raw: PTP_WAIT,
    state: Box<Callback>,
    event: &'a Event,
    // Keep creation, draining and destruction on this executor; no unsafe Send.
    _local: PhantomData<std::rc::Rc<()>>,
}
impl<'a> Wait<'a> {
    fn new(event: &'a Event, generation: u64, notify: Notify, gate: Option<Arc<Gate>>) -> Self {
        let mut state = Box::new(Callback { generation, observed_generation: AtomicU64::new(0),
            calls: AtomicU32::new(0), wait_result: AtomicU32::new(u32::MAX), observed_us: AtomicU64::new(0),
            start: Instant::now(), done: Event::new(), notify, gate });
        let raw = unsafe { CreateThreadpoolWait(Some(ready), Some((&mut *state as *mut Callback).cast()), None).unwrap() };
        Self { raw, state, event, _local: PhantomData }
    }
    fn arm(&self) { unsafe { SetThreadpoolWait(self.raw, Some(self.event.handle()), None); } }
    fn disarm(&self) { unsafe { SetThreadpoolWait(self.raw, None, None); } }
    fn drain(&self) { unsafe { WaitForThreadpoolWaitCallbacks(self.raw, true); } }
    fn received(&self, calls: u32) {
        self.state.done.wait();
        // Observe callback exit, not merely its last notification. No lock is held.
        unsafe { WaitForThreadpoolWaitCallbacks(self.raw, false); }
        assert_eq!(self.state.calls.load(Ordering::Acquire), calls);
        assert_eq!(self.state.wait_result.load(Ordering::Acquire), WAIT_OBJECT_0);
        assert_eq!(self.state.observed_generation.load(Ordering::Acquire), self.state.generation);
    }
}
impl Drop for Wait<'_> {
    fn drop(&mut self) {
        self.disarm();
        self.drain();
        unsafe { CloseThreadpoolWait(self.raw); }
        // state and its done event are destroyed only after all callbacks finished.
        // The lifetime parameter keeps the separately owned input event alive too.
    }
}

fn signal(event: &Event) { assert_ne!(unsafe { SetEvent(event.handle().0) }, 0); }
fn reset(event: &Event) { assert_ne!(unsafe { ResetEvent(event.handle().0) }, 0); }
fn route(owner: &Owner) -> Duration {
    let started = Instant::now();
    owner.wait_reasons(Reason::Video as u32, started + Duration::from_secs(5))
        .expect("GPU callback did not reach the pipeline owner before the deadline");
    started.elapsed()
}

fn callback_lifetimes() {
    let event = Event::new();
    let wait = Wait::new(&event, 41, Notify::default(), None);
    // Signal-before-arm must not be erased by registration. A manual-reset event
    // remains set; the native wait is one-shot and is rearmed only explicitly.
    signal(&event);
    wait.arm();
    wait.received(1);
    wait.disarm(); wait.drain();
    reset(&wait.state.done);
    reset(&event);
    signal(&event);
    wait.drain();
    assert_eq!(wait.state.calls.load(Ordering::Acquire), 1, "disarmed wait delivered a later signal");
    assert_eq!(unsafe { WaitForSingleObject(event.handle().0, 0) }, WAIT_OBJECT_0,
        "disarming the callback must not consume the event");
    wait.arm();
    wait.received(2);
    drop(wait);

    let gate = Gate::new();
    let event = Event::new();
    let wait = Wait::new(&event, 42, Notify::default(), Some(gate.clone()));
    // Released before Wait::drop even if a test assertion unwinds.
    let release = ReleaseGate(gate.clone());
    wait.arm(); signal(&event);
    gate.entered.wait();
    wait.disarm(); // Callback is demonstrably running and has not passed the gate.
    assert_eq!(wait.state.calls.load(Ordering::Acquire), 0);
    std::thread::scope(|scope| {
        let gate = gate.clone();
        let releaser = scope.spawn(move || signal(&gate.release));
        wait.drain();
        releaser.join().unwrap();
    });
    assert_eq!(gate.wait_result.load(Ordering::Acquire), WAIT_OBJECT_0);
    assert_eq!(wait.state.calls.load(Ordering::Acquire), 1, "drain returned before callback completion");
    // This is a stale notification identity, not publication permission. Future
    // production generation handling still needs its own integration tests.
    let current_generation = 43;
    assert_ne!(wait.state.observed_generation.load(Ordering::Acquire), current_generation);
    drop(release);
    drop(wait);
    println!("E4 callbacks: signal-before-arm, disarm/rearm, running-callback drain, old-generation identity OK");
}

#[derive(Clone, Copy, Debug)]
enum Mode { RegisteredBeforeFlush, AlreadyCompletedBeforeRegistration, SignalBeforeWait, InjectRegistrationFailure }

fn copy_case(device: &ID3D11Device, mode: Mode, owner: &Owner, notify: Notify) {
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let context4: ID3D11DeviceContext4 = context.cast().unwrap();
    let device5: ID3D11Device5 = device.cast().unwrap();
    let mut fence: Option<ID3D11Fence> = None;
    unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence).unwrap(); }
    let fence = fence.unwrap();
    let event = Event::new();
    let cleanup = Event::new();
    let wait = Wait::new(&event, 7, notify, None);
    let (width, height) = (256, 128);
    let source = super::super::pixels::texture(device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false)
        .unwrap_or_else(|e| panic!("{e}"));
    let target = super::super::pixels::texture(device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, 0, true)
        .unwrap_or_else(|e| panic!("{e}"));
    let expected: Vec<u8> = (0..width as usize * height as usize * 4)
        .map(|i| (i.wrapping_mul(47).wrapping_add(13) % 251) as u8).collect();
    let mut query = None;
    unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query)).unwrap(); }
    let query: ID3D11Query = query.unwrap();
    // Test-process guard only: do not unwind into a registered HANDLE on failure.
    // All resources are declared above it. Production will retain its existing
    // executor/recording lease during unresolved terminal retirement instead.
    let mut guard = ProbeGuard(true);
    let start = Instant::now();
    unsafe {
        context.UpdateSubresource(&source, 0, None, expected.as_ptr().cast(), width * 4, 0);
        context.CopyResource(&target, &source);
        context.End(&query);
        context4.Signal(&fence, 1).unwrap();
        // Independent, test-only cleanup evidence, including the injected failure.
        fence.SetEventOnCompletion(1, cleanup.handle()).unwrap();
    }
    if matches!(mode, Mode::AlreadyCompletedBeforeRegistration) {
        unsafe { context.Flush(); }
        cleanup.wait();
        assert_eq!(unsafe { fence.GetCompletedValue() }, 1);
    }
    let registered = if matches!(mode, Mode::InjectRegistrationFailure) {
        // Inject at the boundary, without creating an unresolved registration.
        // No real kernel OOM/device removal is claimed.
        Err(HRESULT(0x8007000Eu32 as i32))
    } else {
        unsafe { fence.SetEventOnCompletion(1, event.handle()) }.map_err(|error| error.code())
    };
    // In particular, do not propagate a registration error before this Flush.
    unsafe { context.Flush(); }
    let mut route_wait = Duration::ZERO;
    if matches!(mode, Mode::InjectRegistrationFailure) {
        assert!(registered.is_err());
        cleanup.wait();
        guard.0 = false;
        assert_eq!(unsafe { WaitForSingleObject(event.handle().0, 0) }, WAIT_TIMEOUT);
        assert_eq!(wait.state.calls.load(Ordering::Acquire), 0);
    } else {
        registered.unwrap();
        if matches!(mode, Mode::SignalBeforeWait | Mode::AlreadyCompletedBeforeRegistration) {
            event.wait(); // The event really signalled before arming, not a timing guess.
        }
        wait.arm();
        wait.received(1);
        event.wait(); // Retire the D3D registration independently of the callback.
        cleanup.wait();
        guard.0 = false;
        route_wait = route(owner);
    }
    wait.disarm(); wait.drain();
    let value = unsafe { fence.GetCompletedValue() };
    assert_ne!(value, u64::MAX, "device removal is not successful completion");
    assert_eq!(value, 1);
    let mut done = 0i32;
    let hr = unsafe { (context.vtable().GetData)(context.as_raw(), query.as_raw(),
        (&mut done as *mut i32).cast(), 4, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32) };
    assert_eq!(hr.0, 0, "completion event did not cover QUERY_EVENT: {hr:?}");
    assert_ne!(done, 0);
    let actual = super::read_completed_pixels(device, &context, &target, width, height,
        start + Duration::from_secs(5));
    assert_eq!(actual, expected);
    println!("E4 mode={mode:?} elapsed_us={} callback_since_prepare_us={} route_wait_us={} callbacks={} fence={value} query=S_OK/TRUE pixels=OK",
        start.elapsed().as_micros(), wait.state.observed_us.load(Ordering::Acquire), route_wait.as_micros(), wait.state.calls.load(Ordering::Acquire));
    eprintln!("E4 mode={mode:?} teardown=wait begin");
    drop(wait);
    eprintln!("E4 mode={mode:?} teardown=wait done; releasing D3D resources");
}

#[test]
#[ignore = "manual E4 Windows D3D11 event registration and threadpool callback lifetime probe"]
fn e4_gpu_notification_lifetime() {
    callback_lifetimes();
    let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let device = super::device();
    let id = crate::protocol::MonitorId(1);
    let dispatcher = Dispatcher::start([id].into_iter()).unwrap();
    let owner = dispatcher.pipeline.register(id).unwrap();
    owner.service();
    for mode in [Mode::RegisteredBeforeFlush, Mode::AlreadyCompletedBeforeRegistration,
        Mode::SignalBeforeWait, Mode::InjectRegistrationFailure] {
        eprintln!("E4 mode={mode:?} BEGIN");
        copy_case(&device, mode, &owner, dispatcher.pipeline.notifier());
        eprintln!("E4 mode={mode:?} END (resources released)");
    }
    println!("E4 entry probe complete; production polling unchanged; device-removal/driver-hang not injected");
}

#[cfg(feature = "dev-log")]
#[path = "map_compare.rs"]
mod map_compare;
