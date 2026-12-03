//! Destination completion registrations, owned by the existing capture executor.
//! Cancelling an image never cancels the independent kernel event registration.
use std::{cell::{Cell, RefCell}, ffi::c_void, os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    rc::Rc, sync::atomic::{AtomicU64, Ordering}, time::Instant};
use windows::{core::Interface, Win32::{Foundation::HANDLE, Graphics::Direct3D11::*, System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, PTP_CALLBACK_INSTANCE, PTP_WAIT,
    SetThreadpoolWait, WaitForThreadpoolWaitCallbacks,
}}};
use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::{CreateEventW, WaitForSingleObject, INFINITE}};
use super::{ProbeError, stage, unavailable, pipeline::{Event, Notify}};

#[derive(Clone, Copy)]
pub(super) enum Kind { Conversion, Thumbnail, Still }
impl Kind {
    fn range(self) -> std::ops::Range<usize> {
        match self { Self::Conversion => 0..1, Self::Thumbnail => 1..4, Self::Still => 4..5 }
    }
    #[cfg(feature = "dev-log")]
    fn index(self) -> usize { match self { Self::Conversion => 0, Self::Thumbnail => 1, Self::Still => 2 } }
    #[cfg(feature = "dev-log")]
    fn name(self) -> &'static str { match self { Self::Conversion => "conversion", Self::Thumbnail => "thumbnail", Self::Still => "still" } }
}

struct Callback {
    notify: Notify,
    #[cfg(feature = "dev-log")] start: Instant,
    observed: AtomicU64,
}
unsafe extern "system" fn ready(_: PTP_CALLBACK_INSTANCE, context: *mut c_void, _: PTP_WAIT, _: u32) {
    // Stable Box, drained before destruction. No D3D, allocation, locks or logging.
    let state = unsafe { &*context.cast::<Callback>() };
    #[cfg(feature = "dev-log")]
    let stamp = state.start.elapsed().as_micros().min(u128::from(u64::MAX - 1)) as u64 + 1;
    #[cfg(not(feature = "dev-log"))]
    let stamp = 1;
    state.observed.store(stamp, Ordering::Release);
    state.notify.publish(Event::Gpu);
}

/// The ticket carries completion state, not permission to publish pixels.
/// Its cancellation does not release the registered HANDLE or its slot.
pub(super) struct Ticket(Rc<Cell<bool>>);
impl Ticket { pub fn ready(&self) -> bool { self.0.get() } }

struct Record {
    event: OwnedHandle,
    wait: PTP_WAIT,
    _callback: Box<Callback>,
    fence: ID3D11Fence,
    value: u64,
    registered: bool,
    done: Rc<Cell<bool>>,
    #[cfg(feature = "dev-log")] kind: Kind,
}
impl Record {
    fn handle(&self) -> HANDLE { HANDLE(self.event.as_raw_handle()) }
    fn signalled(&self) -> bool { unsafe { WaitForSingleObject(self.event.as_raw_handle(), 0) == WAIT_OBJECT_0 } }
    fn drain_callbacks(&self) {
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new("completion_retire");
        unsafe {
        SetThreadpoolWait(self.wait, None, None);
        WaitForThreadpoolWaitCallbacks(self.wait, true);
    } }
}
impl Drop for Record {
    fn drop(&mut self) {
        // Normally removed only after signalled(). Terminal cleanup deliberately
        // retains the executor/recording lease if a driver never resolves it.
        if self.registered && unsafe { WaitForSingleObject(self.event.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
            // No evidence of retirement: retain this entire stack/record. The
            // terminal guard has already requested Stop. Never close the handle.
            loop { std::thread::park(); }
        }
        self.drain_callbacks();
        unsafe { CloseThreadpoolWait(self.wait); }
    }
}

/// Exactly 1 conversion, 3 thumbnail, 1 still registrations, including retirees.
/// All methods run on the capture executor; Rc makes cross-thread use impossible.
pub(super) struct Owner {
    records: RefCell<[Option<Record>; 5]>,
    notify: Notify,
    #[cfg(feature = "dev-log")] metrics: RefCell<Metrics>,
}
impl Owner {
    pub fn new(notify: Notify) -> Rc<Self> {
        Rc::new(Self { records: RefCell::new(std::array::from_fn(|_| None)), notify,
            #[cfg(feature = "dev-log")] metrics: RefCell::new(Metrics::default()),
        })
    }
    pub fn has_pending(&self) -> bool { self.records.borrow().iter().any(Option::is_some) }
    pub fn retiring(&self) -> bool { self.records.borrow().iter().flatten().any(|r| Rc::strong_count(&r.done) == 1) }
    pub fn available(&self, kind: Kind) -> bool { kind.range().any(|i| self.records.borrow()[i].is_none()) }
    pub fn service(&self) -> Result<(), ProbeError> {
        let mut records = self.records.borrow_mut();
        for cell in records.iter_mut() {
            let Some(record) = cell.as_ref() else { continue };
            let value = unsafe { record.fence.GetCompletedValue() };
            if value == u64::MAX { return Err(unavailable("The GPU device failed during destination completion")); }
            if !record.signalled() { continue; }
            let value = unsafe { record.fence.GetCompletedValue() };
            if value == u64::MAX { return Err(unavailable("The GPU device failed during destination completion")); }
            if value < record.value { return Err(unavailable("The GPU completion event preceded its fence")); }
            record.drain_callbacks();
            record.done.set(true);
            // service can run inside another domain consumer; its callback may
            // have been cancelled before starting. Retained readiness is required.
            self.notify.publish(Event::Gpu);
            #[cfg(feature = "dev-log")]
            {
                let observed = record._callback.observed.load(Ordering::Acquire).checked_sub(1);
                let serviced = record._callback.start.elapsed().as_micros();
                self.metrics.borrow_mut().record(record.kind, observed, serviced);
            }
            *cell = None;
        }
        Ok(())
    }
    /// Prepare all fallible native ownership BEFORE the caller submits GPU work.
    pub fn prepare(self: &Rc<Self>, device: &ID3D11Device, kind: Kind) -> Result<Option<Prepared>, ProbeError> {
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new("completion_prepare");
        self.service()?;
        let Some(index) = kind.range().find(|&i| self.records.borrow()[i].is_none()) else { return Ok(None) };
        let device5: ID3D11Device5 = stage(device.cast(), "Get the destination fence device")?;
        let mut fence = None;
        stage(unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence) }, "Create the destination fence")?;
        let fence = fence.ok_or_else(|| unavailable("D3D11 did not return the destination fence"))?;
        self.prepare_slot(index, fence, 1, kind).map(Some)
    }
    pub fn prepare_existing(self: &Rc<Self>, fence: &ID3D11Fence, value: u64, kind: Kind) -> Result<Option<Prepared>, ProbeError> {
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new("completion_prepare");
        self.service()?;
        let Some(index) = kind.range().find(|&i| self.records.borrow()[i].is_none()) else { return Ok(None) };
        self.prepare_slot(index, fence.clone(), value, kind).map(Some)
    }
    fn prepare_slot(self: &Rc<Self>, index: usize, fence: ID3D11Fence, value: u64, _kind: Kind) -> Result<Prepared, ProbeError> {
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if raw.is_null() { return Err(unavailable("Create the destination GPU completion event")); }
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut callback = Box::new(Callback { notify: self.notify.clone(), observed: AtomicU64::new(0),
            #[cfg(feature = "dev-log")] start: Instant::now(), });
        let wait = stage(unsafe { CreateThreadpoolWait(Some(ready), Some((&mut *callback as *mut Callback).cast()), None) },
            "Create the destination GPU wait")?;
        let record = Record { event, wait, _callback: callback, fence, value, registered: false, done: Rc::new(Cell::new(false)),
            #[cfg(feature = "dev-log")] kind: _kind };
        // Reserve the slot before returning preparation to the caller.
        self.records.borrow_mut()[index] = Some(record);
        Ok(Prepared { owner: self.clone(), index, submitted: false,
            #[cfg(test)] failure: None })
    }
    /// One actual registered event, bounded by the lifecycle owner's deadline.
    /// No mailbox is consumed here; its pending bits remain for normal service.
    pub fn wait_until(&self, deadline: Instant) -> Result<bool, ProbeError> {
        self.service()?;
        let records = self.records.borrow();
        let Some(record) = records.iter().flatten().next() else { return Ok(true) };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return Ok(false); }
        let millis = left.as_millis().saturating_add(1).min(u128::from(u32::MAX - 1)) as u32;
        let result = unsafe { WaitForSingleObject(record.event.as_raw_handle(), millis) };
        if result == windows_sys::Win32::Foundation::WAIT_TIMEOUT { return Ok(false); }
        if result != WAIT_OBJECT_0 { return Err(unavailable("Wait for destination GPU retirement")); }
        drop(records);
        self.service()?;
        Ok(!self.has_pending())
    }
    /// Terminal path only: the caller has requested Stop/failure first. No
    /// polling, detached reaper, abort or replacement pool can release this owner.
    pub fn drain(&self) {
        for cell in self.records.borrow_mut().iter_mut() { *cell = None; }
    }
}

#[cfg(feature = "dev-log")]
#[derive(Default, Clone, Copy)]
struct Sample { count: u64, without_callback: u64, callback_max: u64, service_max: u128, total_max: u128 }
#[cfg(feature = "dev-log")]
#[derive(Default)]
struct Metrics { samples: [Sample; 3], last: Option<Instant> }
#[cfg(feature = "dev-log")]
impl Metrics {
    fn record(&mut self, kind: Kind, callback: Option<u64>, total: u128) {
        let sample = &mut self.samples[kind.index()];
        sample.count = sample.count.saturating_add(1);
        sample.total_max = sample.total_max.max(total);
        if let Some(at) = callback {
            sample.callback_max = sample.callback_max.max(at);
            sample.service_max = sample.service_max.max(total.saturating_sub(u128::from(at)));
        } else { sample.without_callback = sample.without_callback.saturating_add(1); }
        if self.last.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(1)) { self.flush(); }
    }
    fn flush(&mut self) {
        for kind in [Kind::Conversion, Kind::Thumbnail, Kind::Still] {
            let sample = std::mem::take(&mut self.samples[kind.index()]);
            if sample.count == 0 { continue; }
            let observed = sample.count > sample.without_callback;
            crate::devlog::devlog!("gpu_completion", "stage={} count={} event_without_callback={} submit_to_callback_max_us={:?} callback_to_service_max_us={:?} submit_to_service_max_us={}",
                kind.name(), sample.count, sample.without_callback, observed.then_some(sample.callback_max),
                observed.then_some(sample.service_max), sample.total_max);
        }
        self.last = Some(Instant::now());
    }
}
#[cfg(feature = "dev-log")]
impl Drop for Metrics { fn drop(&mut self) { self.flush(); } }

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum InjectFailure { Signal, Registration }
pub(super) struct Prepared {
    owner: Rc<Owner>, index: usize, submitted: bool,
    #[cfg(test)] failure: Option<InjectFailure>,
}
impl Prepared {
    #[cfg(test)]
    pub fn inject_failure(mut self, failure: InjectFailure) -> Self { self.failure = Some(failure); self }
    pub fn submit(mut self, context: &ID3D11DeviceContext) -> Result<Ticket, ProbeError> {
        let context4: ID3D11DeviceContext4 = stage(context.cast(), "Get the destination fence context")?;
        let mut records = self.owner.records.borrow_mut();
        let record = records[self.index].as_mut().expect("prepared completion slot");
        {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("completion_signal");
            #[cfg(test)]
            if matches!(self.failure, Some(InjectFailure::Signal)) {
                return Err(unavailable("Injected destination Signal failure"));
            }
            stage(unsafe { context4.Signal(&record.fence, record.value) }, "Signal destination GPU completion")?;
        }
        #[cfg(feature = "dev-log")]
        { record._callback.start = Instant::now(); }
        let registration = {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("completion_register");
            #[cfg(test)]
            let inject = matches!(self.failure, Some(InjectFailure::Registration));
            #[cfg(not(test))]
            let inject = false;
            if inject { Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32))) }
            else { unsafe { record.fence.SetEventOnCompletion(record.value, record.handle()) } }
        };
        record.registered = registration.is_ok();
        // Even a failed registration must not strand successfully submitted work.
        {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("completion_flush");
            unsafe { context.Flush(); }
        }
        stage(registration, "Register destination GPU completion")?;
        self.submitted = true;
        unsafe { SetThreadpoolWait(record.wait, Some(record.handle()), None); }
        Ok(Ticket(record.done.clone()))
    }
}
impl Drop for Prepared {
    fn drop(&mut self) { if !self.submitted { self.owner.records.borrow_mut()[self.index] = None; } }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    #[test]
    #[ignore = "manual E4 production completion owner; real D3D copy, cancellation and five fixed slots"]
    pub(in crate::platform::windows) fn e4_production_completion_slots_and_pixels() {
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let device = super::super::event_api_tests::device();
        let context = unsafe { device.GetImmediateContext().unwrap() };
        let dispatcher = super::super::pipeline::Dispatcher::start([crate::protocol::MonitorId(1)].into_iter()).unwrap();
        let route = dispatcher.pipeline.register(crate::protocol::MonitorId(1)).unwrap();
        let owner = Owner::new(dispatcher.pipeline.notifier());
        let source = super::super::pixels::texture(&device, 128, 64, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false).unwrap_or_else(|e| panic!("{e}"));
        let target = super::super::pixels::texture(&device, 128, 64, DXGI_FORMAT_B8G8R8A8_UNORM, 0, true).unwrap_or_else(|e| panic!("{e}"));
        let expected: Vec<u8> = (0..128 * 64 * 4).map(|i| (i * 47 % 251) as u8).collect();
        let kinds = [Kind::Conversion, Kind::Thumbnail, Kind::Thumbnail, Kind::Thumbnail, Kind::Still];
        let prepared: Vec<_> = kinds.into_iter().map(|kind| owner.prepare(&device, kind).unwrap_or_else(|e| panic!("{e}")).unwrap()).collect();
        for kind in [Kind::Conversion, Kind::Thumbnail, Kind::Still] { assert!(!owner.available(kind)); }
        // Test-only process guard: never unwind a registered native HANDLE.
        let mut guard = super::super::event_api_tests::ProbeGuard(true);
        unsafe {
            context.UpdateSubresource(&source, 0, None, expected.as_ptr().cast(), 128 * 4, 0);
            context.CopyResource(&target, &source);
        }
        let mut tickets: Vec<_> = prepared.into_iter().map(|p| p.submit(&context).unwrap_or_else(|e| panic!("{e}"))).collect();
        drop(tickets.pop()); // logical cancellation cannot release the occupied slot
        assert!(owner.retiring());
        assert!(!owner.available(Kind::Still));
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while owner.has_pending() {
            assert!(Instant::now() < deadline, "production completion notification missed its deadline");
            route.service();
            owner.service().unwrap_or_else(|e| panic!("{e}"));
            if owner.has_pending() {
                assert!(Instant::now() < deadline, "production completion notification timed out");
                route.wait(Some(deadline));
            }
        }
        guard.0 = false;
        assert!(tickets.iter().all(Ticket::ready));
        assert!(!owner.retiring());
        for kind in [Kind::Conversion, Kind::Thumbnail, Kind::Still] { assert!(owner.available(kind)); }
        let mut actual = Vec::new();
        let mut map_retries = 0;
        let map_started = Instant::now();
        loop {
            assert!(Instant::now() < deadline,
                "production readback missed its original deadline after {map_retries} map retries");
            if super::super::pixels::poll_rows(&context, &target, 128 * 4, 64,
                |row| actual.extend_from_slice(row),
                #[cfg(feature = "dev-log")] ["e4_owner_map", "e4_owner_rows", "e4_owner_unmap"])
                .unwrap_or_else(|e| panic!("{e}")) { break; }
            // Match Readbacks::poll: a completion notification permits a nonblocking
            // Map attempt; WAS_STILL_DRAWING requires another one-shot GPU wake.
            assert!(actual.is_empty(), "an unavailable Map must not expose rows");
            map_retries += 1;
            let prepared = owner.prepare(&device, Kind::Still)
                .unwrap_or_else(|e| panic!("{e}")).expect("the retired still slot is reusable");
            guard.0 = true;
            let ticket = prepared.submit(&context).unwrap_or_else(|e| panic!("{e}"));
            while !ticket.ready() {
                assert!(Instant::now() < deadline,
                    "production readback retry notification missed its original deadline");
                route.service();
                owner.service().unwrap_or_else(|e| panic!("{e}"));
                if !ticket.ready() { route.wait(Some(deadline)); }
            }
            guard.0 = false;
            assert!(!owner.has_pending());
            assert!(owner.available(Kind::Still));
        }
        assert!(Instant::now() < deadline, "pixel readback exceeded its original deadline");
        println!("E4 readback: map_retries={map_retries} map_elapsed_us={}", map_started.elapsed().as_micros());
        assert_eq!(actual, expected);
        println!("E4 production owner: five bounded slots, cancelled ticket retained, GPU wake, exact pixels, registrations retired");
    }
    #[test]
    #[ignore = "manual E4 production Signal/registration failure with a live neighbouring registration"]
    fn e4_production_failure_preserves_other_registrations() {
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let device = super::super::event_api_tests::device();
        let context = unsafe { device.GetImmediateContext().unwrap() };
        let dispatcher = super::super::pipeline::Dispatcher::start([crate::protocol::MonitorId(1)].into_iter()).unwrap();
        let route = dispatcher.pipeline.register(crate::protocol::MonitorId(1)).unwrap();
        let owner = Owner::new(dispatcher.pipeline.notifier());
        for failure in [InjectFailure::Signal, InjectFailure::Registration] {
            // Prepare both slots before submitting so prepare cannot retire the
            // successful neighbour as a side effect of its initial service call.
            let neighbour = owner.prepare(&device, Kind::Thumbnail).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let failed = owner.prepare(&device, Kind::Still).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let mut guard = super::super::event_api_tests::ProbeGuard(true);
            let ticket = neighbour.submit(&context).unwrap_or_else(|e| panic!("{e}"));
            assert!(failed.inject_failure(failure).submit(&context).is_err());
            assert!(owner.available(Kind::Still));
            assert!(owner.has_pending(), "failure must not destroy another registration");
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while !ticket.ready() {
                assert!(Instant::now() < deadline, "neighbour registration did not retire after failure");
                route.service(); owner.service().unwrap_or_else(|e| panic!("{e}"));
                if !ticket.ready() { route.wait(Some(deadline)); }
            }
            guard.0 = false;
            assert!(!owner.has_pending());
            assert!(owner.available(Kind::Thumbnail));
        }
        println!("E4 production failure: Signal and registration errors release only their own unregistered slot");
    }

}
