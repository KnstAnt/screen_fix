//! Windows notifications and CPU-buffer work share the attempt-lifetime message loop.

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io,
    ptr::{null, null_mut},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}, fence},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use windows_sys::{
    Win32::{
        Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            Power::{
                DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, RegisterSuspendResumeNotification,
                UnregisterSuspendResumeNotification,
            },
            RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification},
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            WindowsAndMessaging::{
                CREATESTRUCTW, CreateWindowExW, DEVICE_NOTIFY_CALLBACK, DefWindowProcW, DestroyWindow, DispatchMessageW,
                EVENT_SYSTEM_DESKTOPSWITCH, GWLP_USERDATA, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PM_REMOVE,
                PeekMessageW, PostQuitMessage, RegisterClassW, WINEVENT_OUTOFCONTEXT, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION,
                WM_NCCREATE, WM_NCDESTROY, WM_QUERYENDSESSION, WM_QUIT, WM_SETTINGCHANGE, WM_WTSSESSION_CHANGE, WNDCLASSW,
                WS_POPUP, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
            },
        },
    },
    w,
};

#[cfg(target_pointer_width = "32")]
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW};
#[cfg(target_pointer_width = "64")]
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW};

use screen_fix_native_observation::{events, wake::WakeEvent};

use crate::{
    CaptureError,
    protocol::{QpcFrequency, QpcTick, ipc::EnvironmentChange},
    session::PauseReason,
};

use crate::platform::windows::{clock, on_input_desktop};

const CLASS_NAME: *const u16 = w!("ScreenFixControllerNotifications");
const DESKTOP_POLL: Duration = Duration::from_millis(100);
/// Backoff after a failed native message wait.
const PUMP_INTERVAL: Duration = Duration::from_millis(10);
pub(super) const SESSION_END_BUDGET: Duration = Duration::from_millis(3800);
pub(super) const SUSPEND_BUDGET: Duration = Duration::from_secs(2);
const LOCK_SCREEN: u32 = 1;
const SLEEP: u32 = 2;
const SECURE_DESKTOP: u32 = 4;
pub(super) const REASON_CAPACITY: usize = 256;

thread_local! {
    static DESKTOP_SIGNALS: Cell<*const Signals> = const { Cell::new(null()) };
}

/// A consistent snapshot of the latest suspend and resume marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SuspendMarks {
    /// The number of suspends observed so far. A reader that sees a larger
    /// value than before knows a suspend happened in between, even if it
    /// missed the marks of an earlier one.
    pub sequence: u64,
    /// QPC of the latest `PBT_APMSUSPEND`, if one was observed and QPC was readable.
    pub suspend: Option<QpcTick>,
    /// QPC of the `PBT_APMRESUMEAUTOMATIC` that followed the latest suspend.
    /// `None` while that suspend has not resumed.
    pub resume: Option<QpcTick>,
}

/// QPC time over an interval with suspended time excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AwakeElapsed {
    Known(Duration),
    /// A needed suspend or resume mark has no QPC, the latest suspend has not
    /// resumed, or more than one suspend fell in the interval. The caller
    /// treats the interval as not evaluable; it never produces a fault.
    Unknown,
}

impl SuspendMarks {
    /// The cleanup budget starts at the native suspend callback. A missing
    /// timestamp cannot certify any remaining time.
    pub(super) fn cleanup_deadline(self) -> Instant {
        let sampled = Instant::now();
        let remaining = self.suspend.zip(clock::qpc().ok()).zip(clock::frequency().ok())
            .and_then(|((at, now), frequency)| u64::try_from(now.0.checked_sub(at.0)?).ok()
                .map(|ticks| SUSPEND_BUDGET.saturating_sub(frequency.duration(ticks))))
            .unwrap_or_default();
        sampled + remaining
    }


    /// QPC time over `[from, to]` excluding the latest suspend interval.
    /// `since` is the suspend `sequence` read at or after `from`: a later suspend
    /// beyond the latest one leaves earlier suspends in the interval unmeasured.
    pub(crate) fn awake_elapsed(
        &self, from: QpcTick, to: QpcTick, since: u64, frequency: QpcFrequency,
    ) -> AwakeElapsed {
        let ticks = |from: QpcTick, to: QpcTick| u64::try_from(to.0.saturating_sub(from.0)).unwrap_or(0);
        let total = ticks(from, to);
        let excluded = if self.sequence == 0 {
            0
        } else if self.sequence > since.saturating_add(1) {
            return AwakeElapsed::Unknown;
        } else {
            match (self.suspend, self.resume) {
                // The latest suspend ended before the interval began.
                (_, Some(resume)) if resume <= from => 0,
                // The latest suspend began after the interval ended.
                (Some(suspend), _) if suspend >= to => 0,
                (Some(suspend), Some(resume)) => ticks(suspend.max(from), resume.min(to)),
                // Open suspend, or a mark without its QPC.
                _ => return AwakeElapsed::Unknown,
            }
        };
        AwakeElapsed::Known(frequency.duration(total.saturating_sub(excluded)))
    }

    /// QPC time from `mark` to `to` excluding the latest suspend interval.
    pub(crate) fn since(&self, mark: AwakeMark, to: QpcTick, frequency: QpcFrequency) -> AwakeElapsed {
        self.awake_elapsed(mark.qpc, to, mark.suspends, frequency)
    }
}

/// A QPC progress mark with the suspend `sequence` read at or after it: the
/// start of an interval measured with sleep excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AwakeMark {
    pub qpc: QpcTick,
    pub suspends: u64,
}

/// The suspend `sequence` last seen by a deadline that restarts after each suspend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SuspendWatch(u64);

impl SuspendWatch {
    pub(crate) fn new(marks: SuspendMarks) -> Self {
        Self(marks.sequence)
    }

    /// A suspend happened since the previous check. The watch moves to `marks`.
    pub(crate) fn slept(&mut self, marks: SuspendMarks) -> bool {
        std::mem::replace(&mut self.0, marks.sequence) != marks.sequence
    }
}

/// The only store of suspend and resume times. The power callback is its sole
/// writer; it never blocks on a reader. A sequence counter, odd while a mark
/// is written, lets readers take consistent snapshots without a lock.
#[derive(Default)]
pub(crate) struct PowerMarks {
    installation: InstallationWatch,
    corrections: [CorrectionWatch; 4],
    version: AtomicU64,
    suspends: AtomicU64,
    suspend_qpc: AtomicI64,
    suspend_known: AtomicBool,
    /// The suspend number that the resume mark follows; zero when none.
    resumed_suspend: AtomicU64,
    resume_qpc: AtomicI64,
}

type DeadlineSender = super::super::pipeline::channel::Sender<Instant>;

/// One video installation can be outstanding. Its owner and Frames each receive
/// the first suspend after registration, even when both are busy across resume.
struct InstallationWatch(concurrent_queue::ConcurrentQueue<[DeadlineSender; 2]>);
impl Default for InstallationWatch {
    fn default() -> Self { Self(concurrent_queue::ConcurrentQueue::bounded(1)) }
}

#[derive(Clone, Copy)]
pub(in crate::platform::windows) enum CorrectionOwner { History, Video, Png, Final }

struct CorrectionWatch(concurrent_queue::ConcurrentQueue<Arc<OnceLock<Instant>>>);
impl Default for CorrectionWatch {
    fn default() -> Self { Self(concurrent_queue::ConcurrentQueue::bounded(1)) }
}

impl PowerMarks {
    pub(super) fn watch_correction(&self, owner: CorrectionOwner) -> (Arc<OnceLock<Instant>>, Option<Instant>) {
        let first = Arc::new(OnceLock::new());
        let _ = self.corrections[owner as usize].0.force_push(first.clone());
        let marks = self.snapshot();
        let initial = (marks.sequence != 0 && marks.resume.is_none()).then(|| marks.cleanup_deadline());
        (first, initial)
    }

    pub(super) fn watch_installation(&self, recipients: [DeadlineSender; 2]) {
        let _ = self.installation.0.force_push(recipients);
    }

    fn write(&self, update: impl FnOnce()) {
        // Windows delivers one registration's power notifications one at a
        // time, so this claim normally succeeds at once. It spins only across
        // another writer's few atomic stores and never waits on a reader.
        let mut version = self.version.load(Relaxed);
        loop {
            if version % 2 == 0 {
                match self.version.compare_exchange_weak(version, version + 1, Acquire, Relaxed) {
                    Ok(_) => break,
                    Err(current) => version = current,
                }
            } else {
                std::hint::spin_loop();
                version = self.version.load(Relaxed);
            }
        }
        fence(Release);
        update();
        self.version.store(version + 2, Release);
    }

    #[cfg(test)]
    pub(super) fn fixture_suspend_resume(&self) {
        self.suspended(Some(QpcTick(1))); self.resumed(Some(QpcTick(2)));
    }

    fn suspended(&self, qpc: Option<QpcTick>) {
        let observed = Instant::now();
        let at = if qpc.is_some() { observed + SUSPEND_BUDGET } else { observed };
        self.write(|| {
            self.suspend_qpc.store(qpc.map_or(0, |qpc| qpc.0), Relaxed);
            self.suspend_known.store(qpc.is_some(), Relaxed);
            self.suspends.fetch_add(1, Relaxed);
            for watch in &self.corrections {
                if let Ok(first) = watch.0.pop() { let _ = first.set(at); }
            }
        });
        if let Ok(recipients) = self.installation.0.pop() {
            for recipient in recipients { recipient.send(at); }
        }
    }

    fn resumed(&self, qpc: Option<QpcTick>) {
        self.write(|| {
            // A resume whose QPC could not be read leaves the suspend open.
            let suspend = if qpc.is_some() { self.suspends.load(Relaxed) } else { 0 };
            self.resume_qpc.store(qpc.map_or(0, |qpc| qpc.0), Relaxed);
            self.resumed_suspend.store(suspend, Relaxed);
        });
    }

    /// Read-only snapshot for every consumer that excludes sleep from QPC intervals.
    pub(crate) fn snapshot(&self) -> SuspendMarks {
        loop {
            let before = self.version.load(Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let sequence = self.suspends.load(Relaxed);
            let suspend = self.suspend_known.load(Relaxed).then(|| QpcTick(self.suspend_qpc.load(Relaxed)));
            let resumed = self.resumed_suspend.load(Relaxed);
            let resume = QpcTick(self.resume_qpc.load(Relaxed));
            fence(Acquire);
            if self.version.load(Relaxed) == before {
                return SuspendMarks {
                    sequence,
                    suspend: suspend.filter(|_| sequence != 0),
                    resume: (sequence != 0 && resumed == sequence).then_some(resume),
                };
            }
        }
    }
}

pub(super) struct SessionEnd {
    pub(super) started: Instant,
    pub(super) cutoff: Result<QpcTick, crate::error::CaptureCause>,
}

pub(in crate::platform::windows) struct BufferRequest {
    pub service: events::BufferService,
    pub ready: SyncSender<Result<events::ForegroundInbox, events::StartError>>,
    pub stop: Arc<AtomicBool>,
    pub done: SyncSender<()>,
}

pub(in crate::platform::windows) struct BufferEndpoint {
    pub requests: SyncSender<BufferRequest>,
    pub wake: Arc<WakeEvent>,
}

struct ActiveBuffer {
    foreground: events::BufferForeground,
    step: Box<dyn FnMut() -> Option<Duration>>,
    stop: Arc<AtomicBool>,
    done: SyncSender<()>,
}

struct BufferLoop {
    requests: Receiver<BufferRequest>,
    active: Option<ActiveBuffer>,
}

impl BufferLoop {
    fn step(&mut self) -> Option<Duration> {
        if let Ok(request) = self.requests.try_recv() {
            let (observer, step) = (request.service)();
            match events::BufferForeground::open(observer) {
                Ok((foreground, inbox)) => {
                    if request.ready.try_send(Ok(inbox)).is_ok() {
                        self.active = Some(ActiveBuffer { foreground, step, stop: request.stop, done: request.done });
                    }
                }
                Err(error) => { let _ = request.ready.try_send(Err(error)); }
            }
        }
        let active = self.active.as_mut()?;
        if active.stop.load(Acquire) {
            let active = self.active.take()?;
            drop(active.step);
            active.foreground.finish();
            let _ = active.done.try_send(());
            return None;
        }
        active.foreground.flush();
        (active.step)()
    }
}

thread_local! {
    // Window messages may reenter while the buffer service owns its mutable borrow.
    static DISPLAY_CHANGED: Cell<bool> = const { Cell::new(false) };
    static BUFFER: RefCell<Option<BufferLoop>> = const { RefCell::new(None) };
}

pub(super) fn take_display_change() -> bool {
    DISPLAY_CHANGED.with(Cell::take)
}

fn service_buffer() -> Option<Duration> {
    // A native call within a service pass can dispatch a sent window message.
    // The suspended pass retains exclusive ownership until that call returns.
    BUFFER.with(|slot| slot.try_borrow_mut().ok()?.as_mut()?.step())
}

/// The environment facts that the notification owner publishes to the
/// controller and the recording owners.
#[derive(Default)]
pub(super) struct EnvironmentSignals {
    pub(super) buffer: OnceLock<BufferEndpoint>,
    /// Pending `EnvironmentChange` bits for the standard input helper.
    pub(super) input: AtomicU32,
    /// Pending `EnvironmentChange` bits for the elevated collector.
    pub(super) elevated: AtomicU32,
    /// When Windows announced that the session ends.
    pub(super) session_end: OnceLock<SessionEnd>,
    /// Written only by the power callback; read through `PowerMarks::snapshot`.
    pub(super) power: PowerMarks,
}

impl EnvironmentSignals {
    /// Publish environment changes to the standard and the elevated owner.
    fn publish(&self, bits: u32) -> bool {
        if bits == EnvironmentChange::Display.bit() && self.session_end.get().is_some() {
            return false;
        }
        self.input.fetch_or(bits, Release);
        self.elevated.fetch_or(bits, Release);
        true
    }
}

#[cfg(test)]
#[test]
fn helpers_consume_pending_environment_checks_independently() {
    let signals = EnvironmentSignals::default();
    let display = EnvironmentChange::Display.bit();
    let settings = EnvironmentChange::Settings.bit();
    signals.publish(display);
    signals.publish(display);
    assert_eq!(signals.input.swap(0, AcqRel), display);
    signals.publish(settings);
    assert_eq!(signals.elevated.swap(0, AcqRel), display | settings);
    assert_eq!(signals.input.swap(0, AcqRel), settings);
    assert_eq!(signals.elevated.swap(0, AcqRel), 0);

    let ending = EnvironmentChange::SessionEnding.bit();
    signals.publish(display);
    signals.publish(settings);
    signals.session_end.get_or_init(|| SessionEnd { started: Instant::now(), cutoff: Ok(QpcTick(5)) });
    signals.publish(ending);
    for pending in [&signals.input, &signals.elevated] {
        assert_eq!(EnvironmentChange::pending_checks(pending.swap(0, AcqRel)), settings | ending);
    }
    assert!(!signals.publish(display));
    assert!(signals.publish(settings));
    for pending in [&signals.input, &signals.elevated] {
        assert_eq!(pending.swap(0, AcqRel), settings);
    }
}

/// One environment pause reason, delivered to the controller.
#[derive(Clone, Copy)]
pub(super) struct ReasonState {
    pub(super) reason: PauseReason,
    pub(super) observed: Option<QpcTick>,
    pub(super) suspend: Option<SuspendMarks>,
    /// The reason holds now.
    pub(super) active: bool,
}

#[cfg(test)]
#[test]
fn full_reason_queue_keeps_surviving_transitions_in_order() {
    let queue = concurrent_queue::ConcurrentQueue::bounded(2);
    for (tick, active) in [(10, true), (20, false), (30, true)] {
        queue.force_push(ReasonState { reason: PauseReason::Sleep, active, observed: Some(QpcTick(tick)), suspend: None }).ok().unwrap();
    }
    let resumed = queue.pop().unwrap();
    let suspended = queue.pop().unwrap();
    assert_eq!((resumed.active, resumed.observed), (false, Some(QpcTick(20))));
    assert_eq!((suspended.active, suspended.observed), (true, Some(QpcTick(30))));
    assert!(queue.is_empty());
}

fn stop_admission_qpc(events: impl Iterator<Item = ReasonState>, opened: QpcTick, stopped: QpcTick) -> QpcTick {
    events.filter(|event| event.active)
        .filter_map(|event| event.observed)
        .fold(stopped, |cutoff, observed| cutoff.min(observed.max(opened)))
}

#[cfg(test)]
#[test]
fn pending_lock_closes_admission_before_stop() {
    let edge = |tick, active| ReasonState { reason: PauseReason::LockScreen,
        observed: Some(QpcTick(tick)), active, suspend: None };
    let cutoff = |events: Vec<ReasonState>| stop_admission_qpc(events.into_iter(), QpcTick(10), QpcTick(30));
    assert_eq!(cutoff(vec![edge(20, true), edge(25, false)]), QpcTick(20));
    assert_eq!(cutoff(vec![edge(20, false), edge(35, true)]), QpcTick(30));
    assert_eq!(cutoff(vec![edge(5, true)]), QpcTick(10));
}

pub(super) struct Notifications {
    signals: Arc<Signals>,
    owner: thread::JoinHandle<()>,
    // Windows invokes this callback independently of either window's message loop.
    _power: PowerRegistration,
}

struct Signals {
    reasons: AtomicU32,
    transitions: concurrent_queue::ConcurrentQueue<ReasonState>,
    shared: Arc<EnvironmentSignals>,
    complete: AtomicBool,
    wake: SyncSender<()>,
    pipeline: super::super::pipeline::Notify,
    /// Auto-reset wake for buffer work and completion.
    stop: Arc<WakeEvent>,
}

impl Signals {
    fn reason(&self, bit: u32, active: bool) -> bool {
        let changed = if active {
            self.reasons.fetch_or(bit, AcqRel) & bit == 0
        } else {
            self.reasons.fetch_and(!bit, AcqRel) & bit != 0
        };
        if changed {
            let reason = match bit {
                SLEEP => PauseReason::Sleep,
                LOCK_SCREEN => PauseReason::LockScreen,
                SECURE_DESKTOP => PauseReason::SecureDesktop,
                _ => unreachable!(),
            };
            let suspend = (bit == SLEEP && active).then(|| self.shared.power.snapshot());
            let observed = match suspend {
                Some(marks) => marks.suspend,
                None if bit == SLEEP => self.shared.power.snapshot().resume,
                None => clock::qpc().ok(),
            };
            let _ = self.transitions.force_push(ReasonState { reason, active, observed, suspend });
            self.shared.publish(EnvironmentChange::Session.bit());
            let _ = self.wake.try_send(());
            self.pipeline.publish(super::super::pipeline::Event::Control);
        }
        changed
    }
}

impl Notifications {
    pub(super) fn spawn(
        shared: Arc<EnvironmentSignals>, wake: SyncSender<()>, pipeline: super::super::pipeline::Notify,
    ) -> Result<(Self, Receiver<Result<(), CaptureError>>), CaptureError> {
        let stop = WakeEvent::new(false)
            .map_err(|error| window_error("Create the Windows notification stop event", error.raw_os_error()))?;
        let stop = Arc::new(stop);
        let (requests, incoming) = mpsc::sync_channel(1);
        shared.buffer.set(BufferEndpoint { requests, wake: stop.clone() })
            .map_err(|_| window_error("Attach the recording buffer twice", None))?;
        let signals = Arc::new(Signals { reasons: AtomicU32::new(0), transitions: concurrent_queue::ConcurrentQueue::bounded(REASON_CAPACITY), shared, complete: AtomicBool::new(false), wake, pipeline, stop });
        let power = PowerRegistration::open(&signals)?;
        let (ready, initialized) = mpsc::sync_channel(1);
        let owned = Arc::clone(&signals);
        let owner = thread::Builder::new().name("capture-buffer".into()).spawn(crate::devlog::inherit(move || {
            struct DetachBuffer;
            impl Drop for DetachBuffer {
                fn drop(&mut self) { BUFFER.with(|slot| slot.borrow_mut().take()); }
            }
            let _detach = DetachBuffer;
            BUFFER.with(|slot| *slot.borrow_mut() = Some(BufferLoop { requests: incoming, active: None }));
            let owner = match Window::open(&owned) {
                Ok(owner) => owner,
                Err(error) => { let _ = ready.try_send(Err(error)); return; }
            };
            owned.reason(SECURE_DESKTOP, !on_input_desktop());
            let _ = ready.try_send(Ok(()));
            let _ = owned.wake.try_send(());
            let mut next_poll = Instant::now() + DESKTOP_POLL;
            loop {
                if !owner.pump() { break; }
                let now = Instant::now();
                if now >= next_poll {
                    owned.reason(SECURE_DESKTOP, !on_input_desktop());
                    next_poll = now + DESKTOP_POLL;
                }
                let next_buffer = service_buffer();
                if owned.complete.load(Acquire) { break; }
                let desktop = next_poll.saturating_duration_since(Instant::now());
                let timeout = next_buffer.map_or(desktop, |delay| delay.min(desktop));
                // Round up, so that less than a millisecond left does not spin.
                let timeout_ms = u32::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(u32::MAX);
                if owned.stop.wait_messages(timeout_ms).is_err() {
                    thread::park_timeout(PUMP_INTERVAL);
                }
                if owned.complete.load(Acquire) { break; }
            }
        })).map_err(|error| window_error("Start the Windows notification owner", error.raw_os_error()))?;
        Ok((Self { signals, owner, _power: power }, initialized))
    }

    pub(super) fn next_reason(&self) -> Option<ReasonState> {
        self.signals.transitions.pop().ok()
    }

    pub(super) fn stop_admission_qpc(&self, opened: QpcTick, stopped: QpcTick) -> QpcTick {
        let pending = self.signals.transitions.len();
        stop_admission_qpc((0..pending).map_while(|_| self.next_reason()), opened, stopped)
    }

    pub(super) fn running(&self) -> bool { !self.owner.is_finished() }

    pub(super) fn finished(&self) {
        if !self.signals.complete.swap(true, AcqRel) {
            // A failed set leaves the owner to see `complete` within DESKTOP_POLL.
            let _ = self.signals.stop.set();
            self.owner.thread().unpark();
        }
    }
}

impl Drop for Notifications {
    fn drop(&mut self) { self.finished(); }
}

struct Window {
    handle: HWND,
    hook: HWINEVENTHOOK,
    wts: bool,
}

impl Window {
    fn open(signals: &Arc<Signals>) -> Result<Self, CaptureError> {
        let instance = unsafe { GetModuleHandleW(null()) };
        if instance.is_null() {
            return Err(native_error("Read the module for controller notifications"));
        }
        let class = WNDCLASSW {
            hInstance: instance, lpszClassName: CLASS_NAME, lpfnWndProc: Some(window_proc),
            ..WNDCLASSW::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            let error = io::Error::last_os_error().raw_os_error();
            if error != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
                return Err(window_error("Register controller notifications", error));
            }
        }
        // The signals are owned by the message loop and outlive the window.
        let handle = unsafe {
            CreateWindowExW(0, CLASS_NAME, null(), WS_POPUP, 0, 0, 0, 0,
                null_mut(), null_mut(), instance, Arc::as_ptr(signals).cast())
        };
        if handle.is_null() {
            return Err(native_error("Create the controller notification window"));
        }
        let mut owner = Self { handle, hook: null_mut(), wts: false };
        if unsafe { WTSRegisterSessionNotification(handle, NOTIFY_FOR_THIS_SESSION) } == 0 {
            return Err(native_error("Subscribe to Windows session notifications"));
        }
        owner.wts = true;
        DESKTOP_SIGNALS.set(Arc::as_ptr(signals));
        owner.hook = unsafe {
            SetWinEventHook(EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH,
                null_mut(), Some(desktop_changed), 0, 0, WINEVENT_OUTOFCONTEXT)
        };
        if owner.hook.is_null() {
            return Err(native_error("Subscribe to Windows desktop switches"));
        }
        Ok(owner)
    }

    fn pump(&self) -> bool {
        let mut message = MSG::default();
        for _ in 0..64 {
            if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 { break; }
            if message.message == WM_QUIT { return false; }
            unsafe { DispatchMessageW(&message) };
        }
        true
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        DESKTOP_SIGNALS.set(null());
        unsafe {
            if !self.hook.is_null() { UnhookWinEvent(self.hook); }
            if self.wts { WTSUnRegisterSessionNotification(self.handle); }
            DestroyWindow(self.handle);
        }
    }
}

struct PowerRegistration {
    handle: HPOWERNOTIFY,
    subscription: Option<Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>>,
    signals: *const Signals,
}

impl PowerRegistration {
    fn open(signals: &Arc<Signals>) -> Result<Self, CaptureError> {
        let signals = Arc::into_raw(Arc::clone(signals));
        let mut subscription = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS { Callback: Some(power_changed), Context: signals.cast_mut().cast() });
        // The boxed native subscription and the strong reference behind its
        // context remain valid until the registration has been removed.
        let handle = unsafe { RegisterSuspendResumeNotification((&mut *subscription as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast(), DEVICE_NOTIFY_CALLBACK) };
        if handle == 0 {
            let error = native_error("Subscribe to Windows suspend and resume");
            unsafe { drop(Arc::from_raw(signals)) };
            return Err(error);
        }
        Ok(Self { handle, subscription: Some(subscription), signals })
    }
}

impl Drop for PowerRegistration {
    fn drop(&mut self) {
        if unsafe { UnregisterSuspendResumeNotification(self.handle) } != 0 {
            unsafe { drop(Arc::from_raw(self.signals)) };
        } else {
            // A failed unregister does not establish that the callback stopped.
            // Keep its native registration data and strong context alive.
            if let Some(subscription) = self.subscription.take() {
                let _ = Box::into_raw(subscription);
            }
        }
    }
}

unsafe extern "system" fn power_changed(context: *const c_void, event: u32, _setting: *const c_void) -> u32 {
    // This is the live reference owned by the callback registration.
    let signals = unsafe { &*context.cast::<Signals>() };
    // A panic must not unwind into the Windows power manager. The body uses
    // only atomics and the bounded wake channel; it takes no lock of its own.
    let _ = catch_unwind(AssertUnwindSafe(|| match event {
        PBT_APMSUSPEND => {
            signals.shared.power.suspended(clock::qpc().ok());
            signals.reason(SLEEP, true);
        }
        PBT_APMRESUMEAUTOMATIC => {
            signals.shared.power.resumed(clock::qpc().ok());
            signals.reason(SLEEP, false);
        }
        _ => {}
    }));
    0
}

unsafe extern "system" fn desktop_changed(
    _: HWINEVENTHOOK, _: u32, window: HWND, object: i32, _: i32, thread: u32, tick: u32,
) {
    // A panic must not unwind into the WinEvent dispatcher.
    let _ = catch_unwind(|| {
        // Out-of-context callbacks are dispatched on this thread. The message
        // loop clears this pointer before removing the hook.
        if let Some(signals) = unsafe { DESKTOP_SIGNALS.get().as_ref() } {
            events::buffer_desktop_switch(crate::protocol::WindowId(window as usize as u64), object, thread, tick);
            signals.reason(SECURE_DESKTOP, !on_input_desktop());
        }
    });
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // A panic must not unwind into the window manager. The body uses only
    // atomics, the once-initialized session-end mark and the bounded wake
    // channel; it takes no lock.
    catch_unwind(AssertUnwindSafe(|| unsafe { handle_message(window, message, wparam, lparam) }))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

unsafe fn handle_message(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_QUERYENDSESSION { return 1; }
    if message == WM_NCCREATE {
        let creation = unsafe { &*(lparam as *const CREATESTRUCTW) };
        unsafe { set_signals(window, creation.lpCreateParams as isize) };
        return 1;
    }
    if message == WM_NCDESTROY {
        unsafe { set_signals(window, 0) };
    }
    // The message owner retains the signals until after DestroyWindow.
    let signals = unsafe { (get_signals(window) as *const Signals).as_ref() };
    let bits = match message {
        WM_DISPLAYCHANGE | WM_DPICHANGED => EnvironmentChange::Display.bit(),
        WM_SETTINGCHANGE => EnvironmentChange::Settings.bit(),
        WM_WTSSESSION_CHANGE => {
            if let Some(signals) = signals {
                let delivered = match u32::try_from(wparam) {
                    Ok(WTS_SESSION_LOCK) => signals.reason(LOCK_SCREEN, true),
                    Ok(WTS_SESSION_UNLOCK) => signals.reason(LOCK_SCREEN, false),
                    _ => false,
                };
                if delivered { return 0; }
            }
            EnvironmentChange::Session.bit()
        }
        WM_ENDSESSION if wparam != 0 => {
            if let Some(signals) = signals {
                // Dispatch during shutdown can reenter this window procedure.
                // Only the first confirmation owns the bounded drain.
                if signals.shared.session_end.get().is_some() { return 0; }
                let end = signals.shared.session_end.get_or_init(|| SessionEnd {
                    started: Instant::now(),
                    cutoff: super::controller_qpc().map_err(|error| error.cause().clone()),
                });
                signals.shared.publish(EnvironmentChange::SessionEnding.bit());
                let _ = signals.wake.try_send(());
                signals.pipeline.publish(super::super::pipeline::Event::Control);
                let deadline = end.started + SESSION_END_BUDGET;
                let mut pending = MSG::default();
                let mut quit_code = None;
                while !signals.complete.load(Acquire) && Instant::now() < deadline {
                    let next_buffer = service_buffer();
                    if signals.complete.load(Acquire) { break; }
                    if unsafe { PeekMessageW(&mut pending, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                        if pending.message == WM_QUIT {
                            quit_code.get_or_insert(pending.wParam as i32);
                            continue;
                        }
                        unsafe { DispatchMessageW(&pending) };
                        continue;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let timeout = next_buffer.map_or(remaining, |delay| delay.min(remaining));
                    let timeout_ms = timeout.as_micros().div_ceil(1000) as u32;
                    if signals.stop.wait_messages(timeout_ms).is_err() {
                        thread::park_timeout(remaining.min(PUMP_INTERVAL));
                    }
                }
                if let Some(code) = quit_code { unsafe { PostQuitMessage(code) }; }
            }
            return 0;
        }
        WM_ENDSESSION => EnvironmentChange::Session.bit(),
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    };
    if let Some(signals) = signals {
        if !signals.shared.publish(bits) { return 0; }
        if matches!(message, WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE) {
            events::buffer_window_message(crate::protocol::WindowId(window as usize as u64), message);
            DISPLAY_CHANGED.with(|pending| pending.set(true));
        }
        signals.pipeline.publish(super::super::pipeline::Event::Control);
    }
    0
}

unsafe fn set_signals(window: HWND, value: isize) {
    #[cfg(target_pointer_width = "32")]
    unsafe { SetWindowLongW(window, GWLP_USERDATA, value as i32) };
    #[cfg(target_pointer_width = "64")]
    unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, value) };
}

unsafe fn get_signals(window: HWND) -> isize {
    #[cfg(target_pointer_width = "32")]
    return unsafe { GetWindowLongW(window, GWLP_USERDATA) } as isize;
    #[cfg(target_pointer_width = "64")]
    return unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) };
}

fn native_error(stage: &'static str) -> CaptureError {
    window_error(stage, io::Error::last_os_error().raw_os_error())
}

fn window_error(stage: &'static str, code: Option<i32>) -> CaptureError {
    CaptureError::owned(crate::package::diagnostics::FailureComponent::Controller, stage, code, stage.to_owned())
}

#[cfg(test)]
#[test]
fn suspend_without_a_timestamp_cannot_start_final_repair() {
    let worker = super::WorkerSession::still_fixture(std::env::temp_dir());
    worker.fixture_repair_ready();
    let stop = worker.lifecycle.lock().stop_deadline;
    worker.lifecycle.environment.power.suspended(None);
    assert_eq!(worker.begin_repair().unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    let facts = worker.lifecycle.lock();
    assert!(facts.repair.is_none());
    assert_eq!(facts.stop_deadline, stop);
}
