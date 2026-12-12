//! One native thread owns the recorder's registered system hotkeys.

use std::{
    collections::VecDeque,
    ptr::null_mut,
    sync::{
        Arc, mpsc::{self, Receiver, SyncSender},
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    thread,
};

use screen_fix_native_observation::{LossCounter, LossSpan, owner::{self, StartupError}, wake::WakeEvent};

use crate::{
    CaptureError,
    protocol::{MessageTickMs, QpcTick},
    session::hotkey::{ControlLoss, DEBUGGER_FUNCTION, HotkeyActivation, HotkeyBindings, RecorderAction},
};

use windows_sys::Win32::{
    Foundation::GetLastError,
    UI::{
        Input::KeyboardAndMouse::{
            GetKeyboardLayoutList, HKL, MAPVK_VK_TO_VSC, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
            MapVirtualKeyExW, RegisterHotKey, ToUnicodeEx, UnregisterHotKey, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_MENU,
        },
        WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, WM_HOTKEY, WM_QUIT,
        },
    },
};

use super::clock;

/// The longest wait for a message before the pump renews its progress mark.
/// It stays well below the controller's 250 ms hotkey progress gap.
const PROGRESS_INTERVAL_MS: u32 = 50;
const MAX_LAYOUTS: usize = 64;
const MAX_PENDING: usize = 16;
/// `ToUnicodeEx` flag bit 2: do not change the keyboard state.
const TO_UNICODE_KEEP_STATE: u32 = 0x4;

pub struct RecorderHotkeys {
    owner: Arc<Owner>,
    inbox: Option<Inbox>,
    returned: Receiver<Inbox>,
    return_to_ui: SyncSender<Inbox>,
}

// Keep the receipt uptime with the native 32-bit tick for retirement filtering.
type Inbox = Receiver<(HotkeyActivation, u64)>;

struct Owner {
    shared: Arc<Shared>,
    thread: Option<thread::JoinHandle<()>>,
    keys: [u16; 4],
}

/// Called by the pump when `take_start` may return an activation or
/// `available` turned false.
pub type HotkeyNotifier = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    stop: AtomicBool,
    /// A manual-reset event set with `stop`, so the pump leaves its wait at once.
    wake: WakeEvent,
    commands: SyncSender<(HotkeyActivation, u64)>,
    consumed: AtomicU64,
    lost: LossCounter,
    before: AtomicI64,
    failed: AtomicBool,
    retired_ms: AtomicU64,
    notify: HotkeyNotifier,
}

impl Shared {
    fn new(notify: HotkeyNotifier) -> Result<(Self, Inbox), CaptureError> {
        let wake = WakeEvent::new(true)
            .map_err(|error| controller_error("Start recorder hotkeys", error.raw_os_error(), error.to_string()))?;
        let (commands, incoming) = mpsc::sync_channel(MAX_PENDING + 1);
        Ok((Self { stop: AtomicBool::new(false), wake, commands, consumed: AtomicU64::new(0),
            lost: LossCounter::default(), before: AtomicI64::new(0), failed: AtomicBool::new(false),
            retired_ms: AtomicU64::new(0), notify },
            incoming))
    }

    /// The pump stops for good: hotkeys are no longer available.
    fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        (self.notify)();
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        // A failed signal leaves the pump to notice `stop` within one interval.
        let _ = self.wake.set();
    }
}

fn eligible(event: HotkeyActivation, now: u64, retired: u64) -> bool {
    if retired == 0 { return true; }
    let age = (now as u32).wrapping_sub(event.message_tick.0);
    age <= i32::MAX as u32 && now.checked_sub(u64::from(age)).is_some_and(|posted| posted > retired)
}

#[derive(Default)]
pub(crate) struct HotkeyBatch {
    events: VecDeque<HotkeyActivation>,
    pub before: Option<QpcTick>,
    pub loss: Option<ControlLoss>,
    pub failed: bool,
}

impl HotkeyBatch {
    pub fn into_events(self) -> impl Iterator<Item = HotkeyActivation> {
        self.events.into_iter()
    }
}

impl RecorderHotkeys {
    /// M1 uses the stub profile, which has no application-pack shortcuts.
    /// P12 supplies the settings UX over these same typed bindings.
    /// The pump calls `notify` from its own thread; see [`HotkeyNotifier`].
    pub fn open(bindings: HotkeyBindings, notify: HotkeyNotifier) -> Result<Self, CaptureError> {
        let (shared, inbox) = Shared::new(notify)?;
        let shared = Arc::new(shared);
        let (return_to_ui, returned) = mpsc::sync_channel(1);
        let owner_data = Arc::clone(&shared);
        let started = owner::spawn("recorder-hotkeys", false, || {}, move |ready| {
            match Registration::open(bindings) {
                Ok(registration) => {
                    if ready.ready(()) && pump(&owner_data, &registration).is_err() {
                        owner_data.fail();
                    }
                }
                Err(error) => ready.fail(error),
            }
        });
        match started {
            Ok((owner, ())) => Ok(Self { owner: Arc::new(Owner { shared, thread: Some(owner.handle), keys: bindings.virtual_keys() }), inbox: Some(inbox), returned, return_to_ui }),
            Err(StartupError::Spawn(error)) => Err(controller_error("Start recorder hotkeys", error.raw_os_error(), error.to_string())),
            Err(StartupError::Failed(error)) => Err(error),
            Err(StartupError::Timeout) => {
                shared.request_stop();
                Err(controller_error("Register recorder hotkeys", None, "Hotkey preflight did not complete."))
            }
        }
    }

    /// Idle UI takes the request to start, then hands consumption to the
    /// controller. Any later system activations remain in their native order.
    pub fn take_start(&mut self) -> Option<HotkeyActivation> {
        if self.inbox.is_none() { self.inbox = self.returned.try_recv().ok(); }
        if !self.ready_for_start() { return None; }
        let inbox = self.inbox.as_mut()?;
        let retired = self.owner.shared.retired_ms.load(Ordering::Acquire);
        for (event, received_ms) in inbox.try_iter().take(MAX_PENDING + 1) {
            self.owner.shared.consumed.fetch_add(1, Ordering::Release);
            if event.action == RecorderAction::Start && eligible(event, received_ms, retired) {
                return Some(event);
            }
        }
        let _ = self.owner.shared.lost.take();
        None
    }

    pub fn available(&self) -> bool { !self.owner.shared.failed.load(Ordering::Acquire) }

    pub fn ready_for_start(&self) -> bool {
        self.inbox.is_some() && clock::uptime_ms() > self.owner.shared.retired_ms.load(Ordering::Acquire)
    }

    pub(crate) fn claim(&mut self) -> Result<ActiveHotkeys, CaptureError> {
        if !self.ready_for_start() {
            return Err(controller_error("Use recorder hotkeys", None, "The hotkey receiver is unavailable."));
        }
        Ok(ActiveHotkeys { owner: self.owner.clone(), inbox: self.inbox.take(), return_to_ui: self.return_to_ui.clone() })
    }
}

pub(crate) struct ActiveHotkeys {
    owner: Arc<Owner>,
    inbox: Option<Inbox>,
    return_to_ui: SyncSender<Inbox>,
}

impl ActiveHotkeys {
    pub(crate) fn virtual_keys(&self) -> [u16; 4] { self.owner.keys }

    pub(crate) fn drain(&self) -> HotkeyBatch {
        let shared = &self.owner.shared;
        let inbox = self.inbox.as_ref().expect("active hotkey receiver");
        let before = shared.before.load(Ordering::Acquire);
        let retired = shared.retired_ms.load(Ordering::Acquire);
        let events = inbox.try_iter().take(MAX_PENDING + 1).filter_map(|(event, received_ms)| {
            shared.consumed.fetch_add(1, Ordering::Release);
            eligible(event, received_ms, retired).then_some(event)
        }).collect();
        let loss = shared.lost.take().map(|span| ControlLoss {
            first: span.first, last: span.last, count: Some(span.count),
        });
        HotkeyBatch { events, before: (before != 0).then_some(QpcTick(before)),
            loss, failed: shared.failed.load(Ordering::Acquire) }
    }
}

impl Drop for ActiveHotkeys {
    fn drop(&mut self) {
        let shared = &self.owner.shared;
        if let Some(inbox) = self.inbox.take() {
            let discarded = inbox.try_iter().take(MAX_PENDING + 1).count();
            shared.consumed.fetch_add(discarded as u64, Ordering::Release);
            let _ = shared.lost.take();
            shared.retired_ms.store(clock::uptime_ms(), Ordering::Release);
            let _ = self.return_to_ui.try_send(inbox);
            (shared.notify)();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.shared.request_stop();
        if let Some(owner) = self.thread.take() {
            let _ = owner.join();
        }
    }
}

struct Registration {
    active: usize,
    virtual_keys: [u16; 4],
}

impl Registration {
    fn open(bindings: HotkeyBindings) -> Result<Self, CaptureError> {
        let mut message = MSG::default();
        // A NULL-window registration is delivered to this thread's queue.
        unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE) };
        let mut virtual_keys = [0_u16; 4];
        let mut layouts = [null_mut(); MAX_LAYOUTS];
        let count = unsafe { GetKeyboardLayoutList(0, null_mut()) };
        if count <= 0 || count as usize > MAX_LAYOUTS
            || unsafe { GetKeyboardLayoutList(MAX_LAYOUTS as i32, layouts.as_mut_ptr()) } != count
        {
            return Err(controller_error("Read installed keyboard layouts", None, "The hotkey layout inventory is unavailable."));
        }
        for (index, action) in RecorderAction::ALL.into_iter().enumerate() {
            let vk = bindings.virtual_key(action);
            if virtual_keys[..index].contains(&vk) {
                return Err(chord_failure(action, vk, None, "This chord is assigned to two recorder actions."));
            }
            for &layout in &layouts[..count as usize] {
                if layout.is_null() || yields_character(vk, layout) {
                    return Err(chord_failure(action, vk, None, "An installed keyboard layout maps this chord to a character or dead key."));
                }
            }
            virtual_keys[index] = vk;
        }
        let mut registration = Self { active: 0, virtual_keys };
        for (index, action) in RecorderAction::ALL.into_iter().enumerate() {
            let vk = virtual_keys[index];
            let ok = unsafe { RegisterHotKey(null_mut(), index as i32 + 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, u32::from(vk)) };
            if ok == 0 {
                let note = if HotkeyBindings::function_of(vk) == u16::from(DEBUGGER_FUNCTION) {
                    "Windows reserves F12 for debugging. Select another function key if this chord is unavailable."
                } else {
                    "Windows could not reserve this chord. Select another function key."
                };
                return Err(chord_failure(action, vk, Some(unsafe { GetLastError() } as i32), note));
            }
            registration.active += 1;
        }
        Ok(registration)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        for index in 0..self.active {
            unsafe { UnregisterHotKey(null_mut(), index as i32 + 1) };
        }
    }
}

fn yields_character(vk: u16, layout: HKL) -> bool {
    let mut held = [0_u8; 256];
    for modifier in [VK_CONTROL, VK_MENU, VK_LCONTROL, VK_LMENU] {
        held[usize::from(modifier)] = 0x80;
    }
    let mut output = [0_u16; 16];
    let scan = unsafe { MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_VSC, layout) };
    (unsafe { ToUnicodeEx(u32::from(vk), scan, held.as_ptr(), output.as_mut_ptr(),
        output.len() as i32, TO_UNICODE_KEEP_STATE, layout) }) != 0
}

/// A hotkey failure, owned by the controller.
fn controller_error(operation: &'static str, native_code: Option<i32>, message: impl Into<String>) -> CaptureError {
    CaptureError::owned(crate::package::diagnostics::FailureComponent::Controller, operation, native_code, message.into())
}

fn chord_failure(action: RecorderAction, vk: u16, code: Option<i32>, message: &str) -> CaptureError {
    controller_error("Validate recorder hotkeys", code, format!(
        "{} (Ctrl+Alt+F{}). {message}", action.name(), HotkeyBindings::function_of(vk),
    ))
}

/// The pump stopped for good: the thread's queue quit, a clock or wait call
/// failed, or the activation sequence ran out.
struct PumpFailed;

/// Deliver the hotkey activations until stop.
fn pump(shared: &Shared, registration: &Registration) -> Result<(), PumpFailed> {
    let mut sequence = 0_u64;
    let mut sent = 0_u64;
    let mut reserved_stop = 0_u64;
    while !shared.stop.load(Ordering::Acquire) {
        let observed = clock::qpc();
        let mut received = Vec::new();
        for _ in 0..32 {
            let mut message = MSG::default();
            if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 { break; }
            if message.message == WM_QUIT {
                return Err(PumpFailed);
            }
            if message.message != WM_HOTKEY {
                unsafe { DispatchMessageW(&message) };
                continue;
            }
            let Some(index) = message.wParam.checked_sub(1).filter(|index| *index < registration.active) else { continue };
            let vk = ((message.lParam as usize >> 16) & 0xffff) as u16;
            let flags = message.lParam as usize & 0xffff;
            if vk != registration.virtual_keys[index] || flags as u32 & (MOD_CONTROL | MOD_ALT) != (MOD_CONTROL | MOD_ALT) {
                continue;
            }
            let at = clock::qpc().map_err(|_| PumpFailed)?;
            if sequence == (1 << 63) - 1 {
                return Err(PumpFailed);
            }
            sequence += 1;
            let activation = HotkeyActivation {
                action: RecorderAction::ALL[index],
                sequence, at, virtual_key: vk, message_tick: MessageTickMs(message.time),
            };
            received.push((activation, clock::uptime_ms()));
        }
        let mut startable = false;
        for (event, received_ms) in received {
            if !eligible(event, received_ms, shared.retired_ms.load(Ordering::Acquire)) { continue; }
            let consumed = shared.consumed.load(Ordering::Acquire);
            // Delivery positions count successful sends only. The reserved Stop
            // occupies its own slot until that exact position is consumed.
            let stop_pending = reserved_stop > consumed;
            let ordinary = sent - consumed - u64::from(stop_pending);
            if ordinary == MAX_PENDING as u64 {
                if event.action != RecorderAction::Stop || stop_pending {
                    shared.lost.note(LossSpan::at(event.at));
                    continue;
                }
                reserved_stop = sent + 1;
            }
            shared.commands.try_send((event, received_ms)).map_err(|_| PumpFailed)?;
            sent += 1;
            startable |= event.action == RecorderAction::Start;
        }
        shared.before.store(observed.map_err(|_| PumpFailed)?.0, Ordering::Release);
        if startable {
            (shared.notify)();
        }
        // Wake on a queued message, on stop, or after the progress interval.
        shared.wake.wait_messages(PROGRESS_INTERVAL_MS).map_err(|_| PumpFailed)?;
    }
    Ok(())
}
