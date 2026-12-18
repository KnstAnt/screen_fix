//! E1 manual API probes. Test-only; no production scheduling changes.
use std::{os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle}, time::Instant};
use windows::{core::Interface, Win32::{Foundation::{HANDLE, HMODULE}, Graphics::{
    Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*,
    Dxgi::{IDXGIAdapter, Common::DXGI_FORMAT_B8G8R8A8_UNORM},
}}};
use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::{CreateEventW, WaitForSingleObject}};

/// Manual-probe safety only. Never use as production cleanup policy.
/// Declared after resources so an unresolved operation cannot unwind into them.
pub(super) struct ProbeGuard(pub bool);
impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.0 {
            eprintln!("Native test callback did not complete: aborting without resource unwinding; see preceding failure (not a GPU fault diagnosis)");
            std::process::abort();
        }
    }
}

pub(super) struct Event(OwnedHandle);
impl Event {
    pub fn new() -> Self {
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        assert!(!raw.is_null(), "CreateEventW: {}", std::io::Error::last_os_error());
        Self(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
    fn handle(&self) -> HANDLE { HANDLE(self.0.as_raw_handle()) }
    fn wait(&self) {
        let result = unsafe { WaitForSingleObject(self.0.as_raw_handle(), 5_000) };
        assert_eq!(result, WAIT_OBJECT_0, "GPU event wait failed/timed out: {result}");
    }
}

pub(super) fn device() -> ID3D11Device {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION,
            Some(&mut device), None, None).unwrap();
    }
    let device = device.unwrap();
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let protected: ID3D11Multithread = context.cast().unwrap();
    let _ = unsafe { protected.SetMultithreadProtected(true) };
    device
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Completion { Fence, InjectSignalFailure, InjectRegistrationFailure }

/// The returned query result, never the wake alone, proves completion.
/// Injected cases omit the primary operation; they do not simulate device removal
/// or claim that a real failed HRESULT cancels queued GPU work.
pub(super) fn copy_completed(
    device: &ID3D11Device, source: &ID3D11Texture2D, target: &ID3D11Texture2D,
    mode: Completion,
) {
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let context3: ID3D11DeviceContext3 = context.cast().unwrap();
    let context4: ID3D11DeviceContext4 = context.cast().unwrap();
    let device5: ID3D11Device5 = device.cast().unwrap();
    let mut fence: Option<ID3D11Fence> = None;
    unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence).unwrap(); }
    let fence = fence.unwrap();
    let primary = Event::new();
    let fallback = Event::new();
    let mut query = None;
    unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query)).unwrap(); }
    let query: ID3D11Query = query.unwrap();
    let mut guard = ProbeGuard(true);
    // Register before submission so ordinary registration failure needs no copy cleanup.
    if matches!(mode, Completion::Fence) {
        unsafe { fence.SetEventOnCompletion(1, primary.handle()).unwrap(); }
    }
    let start = Instant::now();
    unsafe {
        context.CopyResource(target, source);
        context.End(&query);
        if !matches!(mode, Completion::InjectSignalFailure) { context4.Signal(&fence, 1).unwrap(); }
        context3.Flush1(D3D11_CONTEXT_TYPE_ALL, Some(fallback.handle()));
    }
    if matches!(mode, Completion::Fence) {
        primary.wait();
        let value = unsafe { fence.GetCompletedValue() };
        assert_ne!(value, u64::MAX, "device removed; not successful completion");
        assert!(value >= 1);
    }
    // Flush1 registered its own event in every mode; await it independently.
    fallback.wait();
    let mut done = 0i32;
    // The projected Result<()> would erase S_FALSE. Keep the HRESULT.
    let hr = unsafe { (context.vtable().GetData)(context.as_raw(), query.as_raw(),
        (&mut done as *mut i32).cast(), 4, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32) };
    assert_eq!(hr.0, 0, "event is not completion proof: GetData={hr:?}; no retry/poll loop");
    assert_ne!(done, 0, "S_OK but QUERY_EVENT is false");
    guard.0 = false;
    println!("E1 completion={mode:?} elapsed_us={} query=S_OK/TRUE", start.elapsed().as_micros());
}

/// Test-only readback: a completion wake permits Map, but a driver may still
/// return WAS_STILL_DRAWING. Reuse the production one-shot owner and one deadline.
fn read_completed_pixels(device: &ID3D11Device, context: &ID3D11DeviceContext,
    target: &ID3D11Texture2D, width: u32, height: u32, deadline: Instant) -> Vec<u8> {
    let id = crate::protocol::MonitorId(1);
    let dispatcher = super::pipeline::Dispatcher::start([id].into_iter()).unwrap();
    let route = dispatcher.pipeline.register(id).unwrap();
    let owner = super::gpu_completion::Owner::new(dispatcher.pipeline.notifier());
    let mut actual = Vec::new();
    let mut guard = ProbeGuard(false);
    loop {
        assert!(Instant::now() < deadline, "pixel readback exceeded its original deadline");
        if super::pixels::poll_rows(context, target, width as usize * 4, height as usize, false,
            |row| actual.extend_from_slice(row),
            #[cfg(feature = "dev-log")] ["probe_map", "probe_rows", "probe_unmap"])
            .unwrap_or_else(|e| panic!("{e}")) { break; }
        assert!(actual.is_empty(), "unavailable Map exposed rows");
        let prepared = owner.prepare(device, super::gpu_completion::Kind::Still)
            .unwrap_or_else(|e| panic!("{e}")).expect("retired still slot");
        guard.0 = true;
        let ticket = prepared.submit(context).unwrap_or_else(|e| panic!("{e}"));
        while !ticket.ready() {
            assert!(Instant::now() < deadline, "readback retry notification timed out");
            route.service();
            owner.service().unwrap_or_else(|e| panic!("{e}"));
            if !ticket.ready() { route.wait(Some(deadline)); }
        }
        guard.0 = false;
        assert!(!owner.has_pending());
    }
    assert!(Instant::now() < deadline, "pixel readback exceeded its original deadline");
    actual
}

#[test]
#[ignore = "manual E1 Windows D3D11 completion and fallback probe"]
fn e1_gpu_completion_and_fallback() {
    let _apartment = super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let device = device();
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let (width, height) = (256u32, 128u32);
    let source = super::pixels::texture(&device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false)
        .unwrap_or_else(|e| panic!("{e}"));
    let target = super::pixels::texture(&device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, 0, true)
        .unwrap_or_else(|e| panic!("{e}"));
    for (number, mode) in [Completion::Fence, Completion::InjectSignalFailure, Completion::InjectRegistrationFailure].into_iter().enumerate() {
        let expected: Vec<u8> = (0..width as usize * height as usize * 4)
            .map(|i| (i.wrapping_mul(37).wrapping_add(number * 61) % 251) as u8).collect();
        unsafe { context.UpdateSubresource(&source, 0, None, expected.as_ptr().cast(), width * 4, 0); }
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        copy_completed(&device, &source, &target, mode);
        let actual = read_completed_pixels(&device, &context, &target, width, height, deadline);
        assert_eq!(actual, expected, "wrong pixels in {mode:?}");
    }
}

#[test]
fn e1_transfer_types_are_send() {
    fn send<T: Send>() {}
    send::<windows::Graphics::Capture::Direct3D11CaptureFrame>();
    send::<ID3D11Texture2D>();
}

#[path = "event_api_tests/e4.rs"]
mod e4;

/// Exercise the ordinary native dependency (not native's cfg(test) counters).
#[test]
#[ignore = "Release FIFO transport comparison in isolated cargo processes"]
fn fifo_transport_matrix() {
    use super::pipeline::channel::{self, Delivery};
    use std::thread;
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::{GetCurrentProcess, GetProcessTimes}};

    fn cpu_ticks() -> Option<u64> {
        // Same handle query and FILETIME conversion as native process_instance.
        let (mut created, mut exited, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(),
            FILETIME::default(), FILETIME::default());
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
        if ok == 0 { println!("PERF_LAST phase=fifo_cpu expected=success actual=query_failed"); }
        if ok == 0 { return None; }
        let ticks = |v: FILETIME| (u64::from(v.dwHighDateTime) << 32) | u64::from(v.dwLowDateTime);
        Some(ticks(kernel) + ticks(user))
    }

    // A producer drops the displaced payload before send_counted returns.
    // Count those releases independently of optional transport diagnostics.
    // Successful reads take the timestamp and never count as evictions.
    thread_local! { static RELEASED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
    struct Sample(Option<Instant>);
    impl Sample {
        fn elapsed(mut self) -> u128 { self.0.take().unwrap().elapsed().as_nanos() }
    }
    impl Drop for Sample {
        fn drop(&mut self) {
            if self.0.is_some() { RELEASED.with(|count| count.set(count.get() + 1)); }
        }
    }

    const N: usize = 200_000;
    for producers in [1, 4] {
        for case in ["empty", "working", "overflow"] {
            for repeat in 0..=5 {
                let dev = cfg!(feature = "dev-log");
                println!("PERF_LAST phase=fifo_begin dev={dev} case={case} producers={producers} repeat={repeat}");
                let (send, mut recv) = channel::channel::<Sample>(Default::default());
                let mut samples = Vec::with_capacity(N);
                let mut evicted = 0;
                let mut closed = 0;
                let (wall_ns, cpu_100ns) = thread::scope(|scope| {
                    let mut writers = Vec::with_capacity(producers);
                    // Both versions include producer startup and join. Empty
                    // polls keep the requested number of idle senders alive.
                    let idle = (case == "empty").then(|| vec![send.clone(); producers]);
                    let cpu = cpu_ticks().expect("CPU baseline unavailable");
                    let start = Instant::now();
                    if case != "empty" {
                        for i in 0..producers {
                            let tx = send.clone();
                            let writer = thread::Builder::new().spawn_scoped(scope, move || {
                                let mut losses = (0usize, 0usize);
                                for _ in 0..N / producers {
                                    match tx.send_counted(Sample(Some(Instant::now())), |_| ()) {
                                        Delivery::Queued => {}
                                        Delivery::Evicted(()) => losses.0 += 1,
                                        Delivery::Closed => losses.1 += 1,
                                    }
                                }
                                let released = RELEASED.with(|count| count.get());
                                let displaced = released.checked_sub(losses.1).expect("closed payload was not released");
                                if dev { assert_eq!(losses.0, displaced, "eviction diagnostics disagree with releases"); }
                                (displaced, losses.1)
                            }).unwrap_or_else(|_| {
                                println!("PERF_LAST phase=fifo_spawn expected={producers} actual={i} reason=spawn_failed");
                                panic!("FIFO producer unavailable")
                            });
                            writers.push(writer);
                        }
                    }
                    drop(send);
                    if case == "empty" {
                        for _ in 0..N {
                            let at = Instant::now();
                            if recv.try_recv().is_ok() {
                                println!("PERF_LAST phase=fifo_empty expected=empty actual=received");
                                panic!("Unexpected FIFO payload")
                            }
                            samples.push(at.elapsed().as_nanos());
                        }
                    } else if case == "working" {
                        while !recv.is_drained() {
                            if let Ok(at) = recv.try_recv() { samples.push(at.elapsed()); }
                        }
                    }
                    for writer in writers {
                        let lost = writer.join().unwrap_or_else(|_| {
                            println!("PERF_LAST phase=fifo_join expected=success actual=producer_failed");
                            panic!("FIFO producer failed")
                        });
                        evicted += lost.0;
                        closed += lost.1;
                    }
                    if case == "overflow" {
                        while let Ok(at) = recv.try_recv() { samples.push(at.elapsed()); }
                    }
                    let wall = start.elapsed().as_nanos();
                    let used = cpu_ticks().expect("CPU sample unavailable") - cpu;
                    drop(idle);
                    (wall, used)
                });
                let sent = if case == "empty" { 0 } else { N };
                let received = if case == "empty" { 0 } else { samples.len() };
                let expected = if case == "overflow" { channel::CAPACITY } else { sent.saturating_sub(evicted) };
                let drained = recv.is_drained();
                println!("PERF_LAST phase=fifo_verify dev={dev} case={case} producers={producers} repeat={repeat} expected_received={expected} actual_received={received} sent={sent} evicted={evicted} expected_closed=0 closed={closed} drained={drained} wall_ns={wall_ns}");
                assert!(drained && closed == 0 && received == expected && received + evicted == sent);
                assert!(!samples.is_empty() && wall_ns > 0);
                if repeat != 0 {
                    let dist = super::fixture_distribution(&mut samples);
                    let ops_s = N as u128 * 1_000_000_000 / wall_ns;
                    println!("PERF_FIFO transport dev={dev} case={case} producers={producers} repeat={repeat} capacity={} ops={N} sent={sent} received={received} evicted={evicted} closed={closed} wall_ns={wall_ns} cpu_100ns={cpu_100ns} ops_s={ops_s} distribution_ns={dist}", channel::CAPACITY);
                }
            }
        }
    }
}
