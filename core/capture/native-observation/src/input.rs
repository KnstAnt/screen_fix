mod hooks;
mod hid;
mod device;
mod raw;
mod raw_loop;
pub mod loss;

use std::{
    collections::VecDeque,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    ptr::null,
    sync::Arc,
    time::{Duration, Instant},
};

use screen_fix_protocol::ipc::{
    HelperFailure, HelperFailureStage, HelperToCore, HookTimeoutEvidence, InputRegistration, Producer,
    RawInputRegistrationMismatch,
};
use screen_fix_protocol::{QpcFrequency, WindowId};
use screen_fix_protocol::ipc::elevated::WindowInstance;
use windows_sys::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            Performance::QueryPerformanceFrequency,
            Registry::{HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW},
            Threading::{CreateEventW, GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
                ProcessPowerThrottling, SetProcessInformation, WaitForMultipleObjects,
                WaitForSingleObject},
        },
    },
    w,
};

use self::{hooks::Hooks, raw_loop::RawOwner};

const HOOK_PRODUCERS: [Producer; 2] = [Producer::KeyboardHook, Producer::PointerHook];
const MAX_BATCH: usize = 512;
pub(crate) const MAX_POLL_RECORDS: usize = MAX_BATCH * (1 + HOOK_PRODUCERS.len());
const HOOK_POLL_MS: u32 = 4;

#[derive(Debug, Clone, Copy)]
pub struct NativeError {
    pub stage: HelperFailureStage,
    pub code: Option<i32>,
    raw_input_registration: Option<RawInputRegistrationMismatch>,
}

impl NativeError {
    pub fn without_code(stage: HelperFailureStage) -> Self {
        Self { stage, code: None, raw_input_registration: None }
    }

    /// An I/O failure at `stage`, with its operating-system code if any.
    pub(crate) fn io(stage: HelperFailureStage, error: &io::Error) -> Self {
        Self { code: error.raw_os_error(), ..Self::without_code(stage) }
    }

    pub fn into_helper_failure(self) -> HelperFailure {
        HelperFailure {
            stage: self.stage,
            native_code: self.code,
            raw_input_registration: self.raw_input_registration,
        }
    }
}

pub fn last_error(stage: HelperFailureStage) -> NativeError {
    NativeError::io(stage, &io::Error::last_os_error())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HookForeground {
    pub window: WindowId,
    pub thread: u32,
    pub pid: u32,
    pub serial: u64,
}

/// The capture scope of a scoped run, checked by both native owners.
pub trait InputScope: Send + Sync {
    /// The approved foreground window, fixed for the run.
    fn foreground(&self) -> WindowInstance;
    /// The current scope serial while the scope is open. A cheap callback
    /// check, restricted to local atomic state.
    fn hook_open(&self) -> Option<u64>;
    /// Whether the scope is open. The Raw Input owner can recheck desktop,
    /// target and visit away from callbacks.
    fn raw_open(&self) -> bool;
    /// The current scope serial.
    fn serial(&self) -> u64;
}

/// The hook callback reads only the fixed foreground and the current serial.
pub struct HookScope {
    pub foreground: WindowInstance,
    pub open: Box<dyn Fn() -> Option<u64> + Send + Sync>,
}

/// Owned by the Raw Input thread, including any binding updates it receives.
pub struct RawScope {
    pub serial: Box<dyn Fn() -> u64 + Send>,
    pub allowed: Box<dyn FnMut(u64) -> bool + Send>,
}

pub struct CaptureScope {
    pub foreground: WindowInstance,
    /// Cheap callback check, restricted to local atomic state.
    pub hook_open: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    /// The raw owner can recheck desktop, target and visit away from callbacks.
    pub raw_open: Arc<dyn Fn() -> bool + Send + Sync>,
    pub serial: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl InputScope for CaptureScope {
    fn foreground(&self) -> WindowInstance { self.foreground }
    fn hook_open(&self) -> Option<u64> { (self.hook_open)() }
    fn raw_open(&self) -> bool { (self.raw_open)() }
    fn serial(&self) -> u64 { (self.serial)() }
}

pub struct Settings {
    pub qpc_frequency: QpcFrequency,
    pub pen_hid: bool,
}

/// The collector owns delivery and backpressure. Producers never call it
/// from hook callbacks or Raw Input message dispatch.
pub trait Collector {
    fn stop_requested(&self) -> bool;
    fn take_environment(&mut self) -> u32;
    fn ready(&mut self, registration: InputRegistration) -> Result<(), NativeError>;
    fn offer(&mut self, record: HelperToCore) -> Result<(), NativeError>;
    fn offer_hook(&mut self, record: HelperToCore, _proof: Option<HookForeground>) -> Result<(), NativeError> {
        self.offer(record)
    }
    fn flush(&mut self) -> Result<(), NativeError>;
    fn finish(&mut self, owner: BorrowedHandle<'_>) -> Result<(), NativeError>;
}

/// Run the native producer owners until the collector stops or its owner exits.
/// The caller supplies a process/lifetime handle and a wake event for control.
pub fn run(
    settings: Settings,
    owner: BorrowedHandle<'_>,
    control_wake: BorrowedHandle<'_>,
    output: &mut impl Collector,
) -> Result<(), NativeError> {
    run_scoped(settings, owner, control_wake, output, None)
}

pub fn run_scoped(
    settings: Settings,
    owner: BorrowedHandle<'_>,
    control_wake: BorrowedHandle<'_>,
    output: &mut impl Collector,
    scope: Option<Arc<dyn InputScope>>,
) -> Result<(), NativeError> {
    let scopes = scope.map(|scope| {
        let hooks = scope.clone();
        let serial = scope.clone();
        let hook = HookScope { foreground: scope.foreground(), open: Box::new(move || hooks.hook_open()) };
        let raw = RawScope {
            serial: Box::new(move || serial.serial()),
            allowed: Box::new(move |serial| scope.serial() == serial && scope.raw_open()),
        };
        (hook, raw)
    });
    run_with_scopes(settings, owner, control_wake, output, scopes)
}

pub fn run_with_scopes(
    settings: Settings,
    owner: BorrowedHandle<'_>,
    control_wake: BorrowedHandle<'_>,
    output: &mut impl Collector,
    scopes: Option<(HookScope, RawScope)>,
) -> Result<(), NativeError> {
    let mut frequency = 0;
    if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 {
        return Err(last_error(HelperFailureStage::ClockMismatch));
    }
    if u64::try_from(frequency).ok() != Some(settings.qpc_frequency.0.get()) {
        return Err(NativeError::without_code(HelperFailureStage::ClockMismatch));
    }
    if owner_exited(owner)? || output.stop_requested() { return Ok(()); }

    let throttle = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    if unsafe {
        SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling,
            (&throttle as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32)
    } == 0 {
        return Err(last_error(HelperFailureStage::PowerThrottling));
    }
    let hook_timeout = hook_timeout();
    let data_wake = unsafe { CreateEventW(null(), 0, 0, null()) };
    if data_wake.is_null() { return Err(last_error(HelperFailureStage::Startup)); }
    // CreateEventW returned a new unnamed auto-reset event.
    let data_wake = unsafe { OwnedHandle::from_raw_handle(data_wake) };
    let raw_wake = data_wake.try_clone().map_err(|error| NativeError::io(HelperFailureStage::Startup, &error))?;
    let (hook, raw_scope) = scopes.unzip();
    let progress_wake = data_wake.try_clone().map_err(|error| NativeError::io(HelperFailureStage::Startup, &error))?;
    let mut hooks = Hooks::start(hook, progress_wake)?;
    let mut raw = match RawOwner::start(raw_wake, frequency, settings.pen_hid, raw_scope) {
        Ok(raw) => raw,
        Err(error) => { let _ = hooks.stop(); return Err(error); }
    };
    let [touchpad, multi_axis] = raw.optional();
    let ready = InputRegistration {
        raw_keyboard: true, raw_pointer: true,
        keyboard_hook: true, pointer_hook: true, pen_hid: settings.pen_hid, touchpad, multi_axis, hook_timeout,
    };
    let handles = [owner.as_raw_handle(), control_wake.as_raw_handle(), data_wake.as_raw_handle()];
    let mut pending_raw = VecDeque::new();
    let result = output.ready(ready).and_then(|()| collect(output, &handles, &mut raw, &mut hooks, &mut pending_raw));

    let stopped_hooks = hooks.stop();
    let stopped_raw = raw.finish(output.take_environment());
    if owner_exited(owner)? { return result; }
    // Stop both native owners first, then flush the records already collected.
    // The caller retains records already accepted before a producer failure.
    // These records already belong to the collector even if the raw thread
    // could not be joined. Only its unread channel and producer gaps require RawExit.
    let local_result = pending_raw.into_iter().try_for_each(|record| output.offer(record));
    let raw_result = stopped_raw.and_then(|mut raw| {
        local_result?;
        while let Ok(record) = raw.records.try_recv() { output.offer(record)?; }
        for gap in raw.losses.finish() { output.offer(HelperToCore::Gap(gap))?; }
        raw.result
    });
    let hooks_result = stopped_hooks.and_then(|mut hooks| {
        for producer in HOOK_PRODUCERS {
            while let Some((record, proof)) = hooks.read(producer) { output.offer_hook(record, proof)?; }
        }
        Ok(())
    });
    let final_flush = output.finish(owner);
    result.and(raw_result).and(hooks_result).and(final_flush)
}

// Only the comparison helper may reproduce the old periodic feed.
fn periodic_probe() -> bool {
    cfg!(feature="joint-input-probe") && std::env::var_os("SCREEN_FIX_R17_PROBE_ROOT").is_some()
}

fn transition(record: &HelperToCore) -> bool {
    use screen_fix_protocol::ipc::InputSample;
    let HelperToCore::Input(packet) = record else {return false};
    match &packet.sample {
        InputSample::RawKey(_) | InputSample::HookKey(_) => true,
        InputSample::RawPointer(p) => p.button_flags != 0,
        InputSample::HookPointer(p) => p.message != 0x200,
        _ => false,
    }
}

fn collect(
    output: &mut impl Collector, handles: &[HANDLE; 3], raw: &mut RawOwner, hooks: &mut Hooks,
    pending_raw: &mut VecDeque<HelperToCore>,
) -> Result<(), NativeError> {
    let periodic_only = periodic_probe();
    let mut next_progress = Instant::now();
    loop {
        let timeout = if pending_raw.is_empty() { HOOK_POLL_MS } else { 0 };
        let wait = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout) };
        if wait == WAIT_OBJECT_0 { return Ok(()); }
        if wait != WAIT_TIMEOUT && wait != WAIT_OBJECT_0 + 1 && wait != WAIT_OBJECT_0 + 2 {
            return Err(last_error(HelperFailureStage::Transport));
        }
        // The closing path passes any coalesced notices to the Raw Input
        // owner before it drops its registration. This includes session end.
        if output.stop_requested() { return Ok(()); }
        let settings = output.take_environment();
        if settings != 0 { raw.notify(settings)?; }
        for _ in 0..raw_loop::RAW_QUEUE_CAPACITY {
            let Ok(record) = raw.records.try_recv() else { break; };
            if pending_raw.len() == raw_loop::RAW_QUEUE_CAPACITY { pending_raw.pop_front(); }
            pending_raw.push_back(record);
        }
        let mut urgent = false;
        // Keep both hooks eligible on every pass, including during a raw burst.
        for _ in 0..MAX_BATCH {
            let Some(record) = pending_raw.pop_front() else { break; };
            urgent |= transition(&record);
            output.offer(record)?;
        }
        for producer in HOOK_PRODUCERS {
            for _ in 0..MAX_BATCH {
                let Some((record, proof)) = hooks.read(producer) else { break };
                urgent |= transition(&record);
                output.offer_hook(record, proof)?;
            }
        }
        output.flush()?;
        if let Some(failure) = hooks.failure() { return Err(failure); }
        if urgent && !periodic_only {
            raw.request_progress()?;
            hooks.request_progress()?;
        }
        if Instant::now() >= next_progress {
            hooks.request_progress()?;
            next_progress = Instant::now() + Duration::from_millis(12);
        }
        if raw.ended() { return Ok(()); }
    }
}

fn owner_exited(owner: BorrowedHandle<'_>) -> Result<bool, NativeError> {
    match unsafe { WaitForSingleObject(owner.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(last_error(HelperFailureStage::Transport)),
    }
}

/// The value is a REG_SZ or a REG_DWORD; Windows applies at most 1,000 ms (INP-12).
fn hook_timeout() -> HookTimeoutEvidence {
    let mut bytes = [0_u16; 32];
    let mut size = size_of::<[u16; 32]>() as u32;
    let mut kind = 0;
    let result = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Control Panel\\Desktop"), w!("LowLevelHooksTimeout"),
            RRF_RT_REG_SZ | RRF_RT_REG_DWORD, &mut kind, bytes.as_mut_ptr().cast(), &mut size)
    };
    let milliseconds = match (result, kind) {
        (ERROR_FILE_NOT_FOUND, _) => return HookTimeoutEvidence::Absent,
        (ERROR_SUCCESS, REG_DWORD) if size == 4 => {
            let ([low_0, low_1], [high_0, high_1]) = (bytes[0].to_le_bytes(), bytes[1].to_le_bytes());
            Some(u32::from_le_bytes([low_0, low_1, high_0, high_1]))
        }
        (ERROR_SUCCESS, REG_SZ) => {
            let len = bytes.iter().position(|unit| *unit == 0).unwrap_or(bytes.len());
            String::from_utf16(&bytes[..len]).ok().and_then(|text| text.trim().parse::<u32>().ok())
        }
        _ => None,
    };
    milliseconds.map_or(HookTimeoutEvidence::Unavailable, |value| HookTimeoutEvidence::ConfiguredMs(value.min(1_000)))
}

