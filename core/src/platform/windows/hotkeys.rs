//! The session controller owns the system registrations across attempts.

use std::{
    cell::RefCell,
    rc::Rc,
    os::windows::io::AsRawHandle,
    ptr::null_mut,
    sync::{
        Arc, mpsc::{self, Receiver, SyncSender},
    },
    thread,
};

use screen_fix_native_observation::{fifo, wake::WakeEvent};

use crate::{
    CaptureError, config::{ClipboardMode, ResolvedCaptureConfig}, session::SessionHandle,
    protocol::MessageTickMs,
    session::hotkey::{DEBUGGER_FUNCTION, HotkeyActivation, HotkeyBindings, RecorderAction},
};

use windows_sys::Win32::{
    Foundation::GetLastError,
    System::Threading::GetThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            GetKeyboardLayoutList, HKL, MAPVK_VK_TO_VSC, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
            MapVirtualKeyExW, RegisterHotKey, ToUnicodeEx, UnregisterHotKey, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_MENU,
        },
        WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW, WM_HOTKEY, WM_NULL, WM_QUIT,
        },
    },
};

use super::clock;

pub(super) const NATIVE_TURN: usize = 32;

const MAX_LAYOUTS: usize = 64;
const TO_UNICODE_KEEP_STATE: u32 = 0x4;
pub type HotkeyNotifier = Arc<dyn Fn() + Send + Sync>;

enum Settings {
    Register(HotkeyBindings),
    Setup(HotkeyBindings, Option<(ResolvedCaptureConfig, Option<u64>)>),
}

// The UI owns the picker. A later button press can replace the close
// notification, so it carries the same lower bound for WM_HOTKEY.
#[derive(Clone, Copy)]
enum UserInput {
    Dialog,
    Ready(u64),
    Start(u64),
}

impl UserInput {
    fn accepts(self, event: HotkeyActivation, now: u64, retired: u64) -> bool {
        match self {
            Self::Dialog => false,
            Self::Ready(at) | Self::Start(at) => eligible(event, now, retired.max(at)),
        }
    }

    fn take_start(&mut self) -> bool {
        let Self::Start(at) = *self else { return false };
        *self = Self::Ready(at);
        true
    }
}

pub struct RecorderHotkeys {
    controller: thread::JoinHandle<()>,
    settings: fifo::Sender<Settings>,
    start: fifo::Sender<UserInput>,
    dialog_closed_ms: Option<u64>,
    wake: Arc<WakeEvent>,
    registration: Receiver<Result<(), CaptureError>>,
    pub(super) started: Rc<StartResult>,
}

// Only the UI thread touches this receiver. If the native indicator runs first,
// keep the same result until the form takes ownership, including a start error.
pub(super) struct StartResult {
    receiver: Receiver<Result<SessionHandle, CaptureError>>,
    observed: RefCell<Option<Result<Rc<SessionHandle>, CaptureError>>>,
}

impl StartResult {
    pub(super) fn new(receiver: Receiver<Result<SessionHandle, CaptureError>>) -> Self {
        Self { receiver, observed: RefCell::new(None) }
    }

    pub(super) fn take(&self) -> Result<Result<Rc<SessionHandle>, CaptureError>, mpsc::TryRecvError> {
        if let Some(result) = self.observed.take() { return Ok(result); }
        self.receive()
    }

    fn receive(&self) -> Result<Result<Rc<SessionHandle>, CaptureError>, mpsc::TryRecvError> {
        self.receiver.try_recv().map(|result| result.map(Rc::new))
    }

    pub(super) fn observe(&self) -> Option<Rc<SessionHandle>> {
        let mut observed = self.observed.borrow_mut();
        if observed.is_none() { *observed = self.receive().ok(); }
        observed.as_ref()?.as_ref().ok().cloned()
    }
}

impl RecorderHotkeys {
    pub fn open(notify: HotkeyNotifier) -> Result<Self, CaptureError> {
        let wake = Arc::new(WakeEvent::new(false).map_err(wake_error)?);
        let (settings, changes) = fifo::channel_with_capacity(Default::default(), 1);
        let (start, starts) = fifo::channel_with_capacity(Default::default(), 1);
        let (registered, registration) = mpsc::sync_channel(1);
        let (publish, started) = mpsc::sync_channel(1);
        let mut owner = ControllerInput {
            wake: wake.clone(), changes, starts, registered, publish, notify: notify.clone(),
            registration: None, sequence: 0, retired_ms: 0, input: UserInput::Ready(0),
        };
        let controller = thread::Builder::new().name("session-controller".into()).spawn(move || {
            owner.serve();
            drop(owner);
            notify();
        }).map_err(|error| controller_error("Start the session controller", None, error.to_string()))?;
        let started = Rc::new(StartResult::new(started));
        Ok(Self { controller, settings, start, wake, registration, started, dialog_closed_ms: Some(0) })
    }

    pub fn register(&self, bindings: HotkeyBindings) -> Result<(), CaptureError> {
        self.send(Settings::Register(bindings))
    }

    /// Sample only on the user's transition from unchecked to checked.
    pub fn clipboard_opt_in_time() -> u64 { clock::uptime_ms() }

    /// Keep the original opt-in time with each replacement of the complete setup.
    pub fn configure(&self, bindings: HotkeyBindings, config: Option<(ResolvedCaptureConfig, Option<u64>)>)
        -> Result<(), CaptureError>
    {
        self.send(Settings::Setup(bindings, config))
    }

    fn send(&self, value: Settings) -> Result<(), CaptureError> {
        if self.settings.is_closed() {
            return Err(controller_error("Configure recording", None, "Controller unavailable."));
        }
        self.settings.send(value);
        self.wake_controller()
    }

    pub fn start(&self) -> Result<(), CaptureError> {
        let Some(at) = self.dialog_closed_ms else { return Ok(()) };
        self.send_input(UserInput::Start(at))
    }

    pub fn file_dialog(&mut self, open: bool) -> Result<(), CaptureError> {
        if open {
            self.dialog_closed_ms = None;
            self.send_input(UserInput::Dialog)
        } else {
            let at = clock::uptime_ms();
            self.dialog_closed_ms = Some(at);
            self.send_input(UserInput::Ready(at))
        }
    }

    fn send_input(&self, command: UserInput) -> Result<(), CaptureError> {
        if matches!(self.start.send_counted(command, |_| ()), fifo::Delivery::Closed) {
            return Err(controller_error("Update recorder input", None, "Controller unavailable."));
        }
        self.wake_controller()
    }

    pub fn registration(&self) -> Result<Result<(), CaptureError>, mpsc::TryRecvError> {
        self.registration.try_recv()
    }

    pub fn started(&self) -> Result<Result<Rc<SessionHandle>, CaptureError>, mpsc::TryRecvError> {
        self.started.take()
    }

    fn wake_controller(&self) -> Result<(), CaptureError> {
        let Err(error) = self.wake.set() else { return Ok(()) };
        // Same wait, no second command. PeekMessageW creates the queue before
        // the idle wait. A thread still starting checks the FIFO before sleeping.
        if !self.controller.is_finished() {
            let id = unsafe { GetThreadId(self.controller.as_raw_handle()) };
            if id != 0 && unsafe { PostThreadMessageW(id, WM_NULL, 0, 0) } != 0 {
                return Ok(());
            }
        }
        // A command may already be queued. A later Windows message must
        // not turn a reported wake failure into a delayed Start. Closing
        // settings also uses the existing Stop path for an active attempt.
        self.settings.close();
        self.start.close();
        Err(wake_error(error))
    }
}

impl Drop for RecorderHotkeys {
    fn drop(&mut self) {
        self.settings.close();
        let _ = self.wake_controller();
    }
}

pub(super) struct ControllerInput {
    pub(super) wake: Arc<WakeEvent>,
    changes: fifo::Receiver<Settings>,
    starts: fifo::Receiver<UserInput>,
    input: UserInput,
    registered: SyncSender<Result<(), CaptureError>>,
    publish: SyncSender<Result<SessionHandle, CaptureError>>,
    notify: HotkeyNotifier,
    registration: Option<Registration>,
    sequence: u64,
    retired_ms: u64,
}

fn wake_error(error: std::io::Error) -> CaptureError {
    controller_error("Service controller events", error.raw_os_error(), error.to_string())
}

impl ControllerInput {
    fn configure(&mut self, bindings: HotkeyBindings) -> bool {
        let result = if self.registration.as_ref().map(|r| r.virtual_keys) == Some(bindings.virtual_keys()) {
            Ok(())
        } else {
            self.registration = None;
            Registration::open(bindings).map(|registration| self.registration = Some(registration))
        };
        if self.registered.try_send(result).is_err() { return false; }
        (self.notify)();
        true
    }

    fn serve(&mut self) {
        let mut config = None;
        while !self.closed() {
            let mut trigger = None;
            self.read_input();
            if !matches!(self.input, UserInput::Start(_)) {
                let mut remaining = NATIVE_TURN;
                while remaining > 0 {
                    match self.next(&mut remaining) {
                        Ok(Some(event)) if event.action == RecorderAction::Start => {
                            trigger = Some(event);
                            break;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(_) => return,
                    }
                }
            }
            let start = self.input.take_start() || trigger.is_some();
            // UI publishes its complete settings before signalling a button Start.
            match self.changes.try_recv() {
                Ok(Settings::Register(bindings)) => {
                    config = None;
                    if !self.configure(bindings) { return; }
                    continue;
                }
                Ok(Settings::Setup(bindings, latest)) => {
                    config = latest.filter(|_| self.registration.as_ref().is_some_and(|r| r.virtual_keys == bindings.virtual_keys()));
                }
                Err(_) => {}
            }
            if start && !self.closed() {
                if let (Some(registration), Some((ready, enabled_at))) = (&self.registration, config.take()) {
                    let ready = ready.with_clipboard(clipboard_mode(enabled_at, self.retired_ms));
                    let pending = match super::controller::prepare_attempt(ready, registration.virtual_keys, self.wake.clone(), trigger) {
                        Ok((handle, run)) => {
                            // Even if the UI left during preparation, finish through
                            // the normal stop path. Dropping its handle requests Stop.
                            let delivered = self.publish.try_send(Ok(handle)).is_ok();
                            (self.notify)();
                            let pending = run(self);
                            if !delivered { return; }
                            pending
                        }
                        Err(error) => {
                            let pending = self.retire();
                            if self.publish.try_send(Err(error)).is_err() { return; }
                            (self.notify)();
                            pending
                        }
                    };
                    if self.closed() || self.registration.is_none() { return; }
                    if let Some(bindings) = pending && !self.configure(bindings) { return; }
                    continue;
                }
            }
            if self.closed() || self.wake.wait_messages(u32::MAX).is_err() { break; }
        }
    }

    fn read_input(&mut self) {
        if let Ok(input) = self.starts.try_recv() { self.input = input; }
    }

    pub(super) fn retire(&mut self) -> Option<HotkeyBindings> {
        self.retired_ms = clock::uptime_ms();
        self.read_input();
        self.input.take_start();
        // An edit raced with the previous launch. A new attempt needs a fresh
        // configuration after the UI consumes the previous result.
        match self.changes.try_recv() {
            Ok(Settings::Register(bindings)) => Some(bindings),
            _ => None,
        }
    }

    pub(super) fn closed(&self) -> bool { self.changes.is_closed() }

    pub(super) fn next(&mut self, remaining: &mut usize) -> Result<Option<HotkeyActivation>, CaptureError> {
        let mut message = MSG::default();
        while *remaining > 0 {
            if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 { break; }
            *remaining -= 1;
            if message.message == WM_QUIT {
                self.registration = None;
                return Err(controller_error("Service recorder hotkeys", None, "The controller message loop closed."));
            }
            if message.message != WM_HOTKEY {
                unsafe { DispatchMessageW(&message) };
                continue;
            }
            self.read_input();
            if matches!(self.input, UserInput::Dialog) { continue; }
            let Some(registration) = self.registration.as_ref() else { continue };
            let Some(index) = message.wParam.checked_sub(1).filter(|index| *index < registration.active) else { continue };
            let vk = ((message.lParam as usize >> 16) & 0xffff) as u16;
            let flags = message.lParam as usize & 0xffff;
            if vk != registration.virtual_keys[index] || flags as u32 & (MOD_CONTROL | MOD_ALT) != (MOD_CONTROL | MOD_ALT) {
                continue;
            }
            let at = clock::qpc().map_err(|error| error.to_error(crate::package::diagnostics::FailureComponent::Controller))?;
            if self.sequence == (1 << 63) - 1 {
                return Err(controller_error("Service recorder hotkeys", None, "Recorder command sequence exhausted."));
            }
            self.sequence += 1;
            let event = HotkeyActivation {
                action: RecorderAction::ALL[index], sequence: self.sequence, at,
                virtual_key: vk, message_tick: MessageTickMs(message.time),
            };
            if self.input.accepts(event, clock::uptime_ms(), self.retired_ms) { return Ok(Some(event)); }
        }
        Ok(None)
    }
}

// A late setup edit can carry an opt-in already consumed by a failed Start.
// At equal Windows ticks the order is unknown, so keep capture disabled.
fn clipboard_mode(enabled_at: Option<u64>, retired_ms: u64) -> ClipboardMode {
    if enabled_at.is_some_and(|at| at > retired_ms) { ClipboardMode::OptIn } else { ClipboardMode::Disabled }
}

fn eligible(event: HotkeyActivation, now: u64, retired: u64) -> bool {
    if retired == 0 { return true; }
    let age = (now as u32).wrapping_sub(event.message_tick.0);
    age <= i32::MAX as u32 && now.checked_sub(u64::from(age)).is_some_and(|posted| posted > retired)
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

#[cfg(test)]
#[test]
fn retirement_compares_post_time_across_uptime_wrap() {
    let now = (1_u64 << 32) + 2;
    let event = HotkeyActivation { action: RecorderAction::Start, sequence: 1, at: crate::protocol::QpcTick(1),
        message_tick: MessageTickMs(u32::MAX), virtual_key: 1 };
    assert!(!eligible(event, now, now - 3));
    assert!(eligible(event, now, now - 4));
}

#[cfg(test)]
#[test]
fn picker_discards_all_commands_including_messages_read_after_close() {
    for action in RecorderAction::ALL {
        let event = HotkeyActivation { action, sequence: 1, at: crate::protocol::QpcTick(1),
            message_tick: MessageTickMs(99), virtual_key: 1 };
        assert!(!UserInput::Dialog.accepts(event, 100, 0));
        for input in [UserInput::Ready(100), UserInput::Start(100)] {
            assert!(!input.accepts(event, 102, 0));
            assert!(!input.accepts(HotkeyActivation { message_tick: MessageTickMs(100), ..event }, 102, 0));
            let later = HotkeyActivation { message_tick: MessageTickMs(101), ..event };
            assert!(input.accepts(later, 102, 0));
            assert!(!input.accepts(later, 102, 101));
        }
    }
}

#[cfg(test)]
#[test]
fn picker_supersedes_a_pending_click_and_close_never_starts_an_attempt() {
    let (send, mut receive) = fifo::channel_with_capacity(Default::default(), 1);
    send.send(UserInput::Start(0));
    send.send(UserInput::Dialog);
    assert!(matches!(receive.try_recv(), Ok(UserInput::Dialog)));
    send.send(UserInput::Ready(100));
    assert!(!receive.try_recv().unwrap().take_start());
    send.send(UserInput::Ready(101));
    send.send(UserInput::Start(101));
    let mut latest = receive.try_recv().unwrap();
    assert!(latest.take_start());
    assert!(!latest.take_start());
    assert!(matches!(latest, UserInput::Ready(101)));
}

#[cfg(test)]
#[test]
fn indicator_keeps_a_start_failure_for_the_form_after_disconnect() {
    let (send, receive) = mpsc::sync_channel(1);
    let start = StartResult::new(receive);
    assert!(start.observe().is_none());
    assert!(send.send(Err(controller_error("Start", None, "failed"))).is_ok());
    drop(send);
    assert!(start.observe().is_none());
    assert!(start.observe().is_none());
    assert!(matches!(start.take(), Ok(Err(_))));
    assert!(matches!(start.take(), Err(mpsc::TryRecvError::Disconnected)));
}

#[cfg(test)]
#[test]
fn late_setup_cannot_reuse_clipboard_after_a_failed_start() {
    let checked = Some(1_000);
    assert_eq!(clipboard_mode(checked, 0), ClipboardMode::OptIn);
    let retired = 5_100;
    // The pen edit was delivered after retire, but carries the original click.
    assert_eq!(clipboard_mode(checked, retired), ClipboardMode::Disabled);
    assert_eq!(clipboard_mode(Some(retired), retired), ClipboardMode::Disabled);
    assert_eq!(clipboard_mode(None, retired), ClipboardMode::Disabled);
    let checked_again = Some(retired + 1);
    assert_eq!(clipboard_mode(checked_again, retired), ClipboardMode::OptIn);
    assert_eq!(clipboard_mode(checked_again, retired + 2), ClipboardMode::Disabled);
}
