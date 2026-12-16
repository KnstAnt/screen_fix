//! Windows notifications and CPU-buffer work share the attempt-lifetime message loop.

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io,
    ptr::{null, null_mut},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire}},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "dev-log")]
use std::sync::atomic::{AtomicI64, Ordering::{Relaxed, Release}};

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
    protocol::{MonitorId, QpcFrequency, QpcTick, ipc::EnvironmentChange},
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SuspendMarks {
    /// The number of suspends observed so far. A reader that sees a larger
    /// value than before knows a suspend happened in between, even if it
    /// missed the marks of an earlier one.
    pub sequence: u64,
    /// QPC of the latest `PBT_APMSUSPEND`, if one was observed and QPC was readable.
    pub suspend: Option<QpcTick>,
    /// QPC of the `PBT_APMRESUMEAUTOMATIC` that followed the latest suspend.
    /// `None` while the resume is absent or its QPC is unknown.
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
    pub(super) fn cleanup_deadline(suspend: Option<QpcTick>, deadline: Instant) -> Instant {
        let sampled = Instant::now();
        let remaining = suspend.zip(clock::qpc().ok()).zip(clock::frequency().ok())
            .and_then(|((at, now), frequency)| u64::try_from(now.0.checked_sub(at.0)?).ok()
                .map(|ticks| SUSPEND_BUDGET.saturating_sub(frequency.duration(ticks))))
            .unwrap_or_default();
        deadline.min(sampled + remaining)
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

/// The callback stamps each event once. A deadline distinguishes suspend
/// from resume even when Windows could not supply a QPC.
#[derive(Clone, Copy)]
struct PowerEvent {
    sequence: u64,
    observed: Option<QpcTick>,
    deadline: Option<Instant>,
}

#[derive(Default)]
pub(in crate::platform::windows) struct PowerState {
    pub(super) marks: SuspendMarks,
    deadline: Option<Instant>,
}

impl PowerState {
    fn apply(&mut self, event: PowerEvent) {
        if event.sequence == 0 || event.sequence < self.marks.sequence { return; }
        if event.sequence != self.marks.sequence {
            self.marks = SuspendMarks { sequence: event.sequence, ..Default::default() };
            self.deadline = None;
        }
        if let Some(deadline) = event.deadline {
            self.marks.suspend = event.observed;
            self.deadline = Some(deadline);
        } else {
            // A missing resume timestamp leaves this suspend open. Never
            // borrow a suspend tick from another cycle after an eviction.
            self.marks.resume = event.observed;
        }
    }

    pub(super) fn cleanup_deadline(&self) -> Instant {
        SuspendMarks::cleanup_deadline(self.marks.suspend, self.deadline.unwrap_or_else(Instant::now))
    }
}

pub(in crate::platform::windows) struct PowerQueue {
    events: concurrent_queue::ConcurrentQueue<PowerEvent>,
    #[cfg(feature = "dev-log")]
    lost: AtomicU64,
}

impl Default for PowerQueue {
    fn default() -> Self {
        Self { events: concurrent_queue::ConcurrentQueue::bounded(super::super::pipeline::channel::CAPACITY),
            #[cfg(feature = "dev-log")] lost: AtomicU64::default() }
    }
}

impl PowerQueue {
    fn push(&self, event: PowerEvent) -> Option<PowerEvent> {
        self.events.force_push(event).ok().flatten()
    }

    #[cfg(feature = "dev-log")]
    fn report_drop(&self, log: &crate::devlog::CallbackLog, receiver: &str, monitor: Option<MonitorId>, lost: Option<PowerEvent>) {
        if let Some(old) = lost {
            let at = clock::qpc().ok().map(|tick| tick.0);
            let count = self.lost.fetch_add(1, Relaxed).wrapping_add(1);
            log.dropped(format_args!("channel=power receiver={receiver} monitor={monitor:?} event=drop kind={} sequence={} original_qpc={:?} detected_qpc={at:?} lost={count}",
                if old.deadline.is_some() { "suspend" } else { "resume" }, old.sequence, old.observed.map(|tick| tick.0)));
        }
    }

    pub(in crate::platform::windows) fn receive(&self, local: &mut PowerState) -> SuspendMarks {
        for _ in 0..super::super::pipeline::channel::CAPACITY {
            let Ok(event) = self.events.pop() else { break; };
            local.apply(event);
        }
        local.marks
    }
}

/// Each monitor has separate capture and video consumers. An epoch change
/// does not create another consumer or reset its suspend sequence.
pub(in crate::platform::windows) struct MonitorPower {
    queue: Arc<PowerQueue>,
    state: PowerState,
}

impl MonitorPower {
    pub(in crate::platform::windows) fn receive(&mut self) -> SuspendMarks {
        self.queue.receive(&mut self.state)
    }
}

#[derive(Default)]
pub(in crate::platform::windows) struct PowerChannels {
    // Only the callback numbers notifications. No reader samples this counter.
    sequence: AtomicU64,
    installation: InstallationWatch,
    corrections: [CorrectionWatch; 4],
    repair: [PowerQueue; 4],
    pub(super) controller: PowerQueue,
    pub(in crate::platform::windows) input: PowerQueue,
    pub(in crate::platform::windows) selector: PowerQueue,
    pub(in crate::platform::windows) frames: PowerQueue,
    pub(in crate::platform::windows) stills: PowerQueue,
    monitors: Vec<(MonitorId, Arc<PowerQueue>, Arc<PowerQueue>)>,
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

impl PowerChannels {
    pub(super) fn new(ids: impl Iterator<Item = MonitorId>) -> Self {
        Self { monitors: ids.map(|id| (id, Arc::default(), Arc::default())).collect(), ..Self::default() }
    }

    pub(in crate::platform::windows) fn monitor(&self, id: MonitorId, video: bool) -> Option<MonitorPower> {
        let (_, capture, encoder) = self.monitors.iter().find(|(target, _, _)| *target == id)?;
        Some(MonitorPower { queue: Arc::clone(if video { encoder } else { capture }), state: Default::default() })
    }

    pub(super) fn watch_correction(&self, owner: CorrectionOwner, local: &mut PowerState) -> (Arc<OnceLock<Instant>>, Option<Instant>) {
        let first = Arc::new(OnceLock::new());
        let _ = self.corrections[owner as usize].0.force_push(first.clone());
        let marks = self.repair[owner as usize].receive(local);
        let initial = (marks.sequence != 0 && marks.resume.is_none()).then(|| local.cleanup_deadline());
        (first, initial)
    }

    pub(super) fn watch_installation(&self, recipients: [DeadlineSender; 2]) {
        let _ = self.installation.0.force_push(recipients);
    }

    fn publish(&self, suspended: bool, observed: Option<QpcTick>, started: Instant,
        #[cfg(feature = "dev-log")] log: &crate::devlog::CallbackLog,
    ) -> PowerEvent {
        let deadline = suspended.then(|| if observed.is_some() { started + SUSPEND_BUDGET } else { started });
        let sequence = if suspended { self.sequence.fetch_add(1, AcqRel).wrapping_add(1) } else { self.sequence.load(Acquire) };
        let event = PowerEvent { sequence, observed, deadline };
        // Register before draining on the reader side. Publish before taking
        // registrations here, so a registration racing suspend sees its bound.
        #[cfg(not(feature = "dev-log"))]
        for queue in &self.repair { let _ = queue.push(event); }
        #[cfg(feature = "dev-log")]
        let lost_repair = self.repair.each_ref().map(|queue| queue.push(event));
        if let Some(at) = deadline {
            for watch in &self.corrections {
                if let Ok(first) = watch.0.pop() { let _ = first.set(at); }
            }
            if let Ok(recipients) = self.installation.0.pop() {
                for recipient in recipients { recipient.send(at); }
            }
        }
        // Examine displaced events only after notifying deadline recipients.
        // The log timestamps detection, not the earlier push.
        #[cfg(feature = "dev-log")]
        for ((queue, lost), name) in self.repair.iter().zip(lost_repair).zip(["history","video_repair","png_repair","final"]) {
            queue.report_drop(log, name, None, lost);
        }
        let deliver = |queue: &PowerQueue, #[cfg(feature = "dev-log")] name, #[cfg(feature = "dev-log")] id| {
            let _old = queue.push(event);
            #[cfg(feature = "dev-log")]
            queue.report_drop(log, name, id, _old);
        };
        deliver(&self.controller, #[cfg(feature = "dev-log")] "controller", #[cfg(feature = "dev-log")] None);
        deliver(&self.input, #[cfg(feature = "dev-log")] "input", #[cfg(feature = "dev-log")] None);
        deliver(&self.selector, #[cfg(feature = "dev-log")] "selector", #[cfg(feature = "dev-log")] None);
        deliver(&self.frames, #[cfg(feature = "dev-log")] "frames", #[cfg(feature = "dev-log")] None);
        deliver(&self.stills, #[cfg(feature = "dev-log")] "stills", #[cfg(feature = "dev-log")] None);
        for (_id, capture, video) in &self.monitors {
            deliver(capture, #[cfg(feature = "dev-log")] "capture", #[cfg(feature = "dev-log")] Some(*_id));
            deliver(video, #[cfg(feature = "dev-log")] "video", #[cfg(feature = "dev-log")] Some(*_id));
        }
        event
    }

    #[cfg(test)]
    pub(super) fn fixture_suspend_resume(&self) {
        for (active, tick) in [(true, 1), (false, 2)] {
            self.publish(active, Some(QpcTick(tick)), Instant::now(),
                #[cfg(feature = "dev-log")] &crate::devlog::CallbackLog::current());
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
    pub done: SyncSender<()>,
}

pub(in crate::platform::windows) struct BufferEndpoint {
    pub requests: SyncSender<Option<BufferRequest>>,
    pub wake: Arc<WakeEvent>,
}

struct ActiveBuffer {
    foreground: events::BufferForeground,
    step: Box<dyn FnMut() -> Option<Duration>>,
    done: SyncSender<()>,
}

struct BufferLoop {
    requests: Receiver<Option<BufferRequest>>,
    active: Option<ActiveBuffer>,
}

impl BufferLoop {
    fn step(&mut self) -> Option<Duration> {
        if let Ok(command) = self.requests.try_recv() {
            let Some(request) = command else {
                let active = self.active.take()?;
                drop(active.step);
                active.foreground.finish();
                let _ = active.done.try_send(());
                return None;
            };
            let (observer, step) = (request.service)();
            match events::BufferForeground::open(observer) {
                Ok((foreground, inbox)) => {
                    if request.ready.try_send(Ok(inbox)).is_ok() {
                        self.active = Some(ActiveBuffer { foreground, step, done: request.done });
                    }
                }
                Err(error) => { let _ = request.ready.try_send(Err(error)); }
            }
        }
        let active = self.active.as_mut()?;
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

pub(super) struct EnvironmentChecks(concurrent_queue::ConcurrentQueue<u32>);

impl Default for EnvironmentChecks {
    fn default() -> Self { Self(concurrent_queue::ConcurrentQueue::bounded(REASON_CAPACITY)) }
}

impl EnvironmentChecks {
    pub(super) fn send(&self, bits: u32) { let _ = self.0.force_push(bits); }

    pub(super) fn take(&self) -> u32 {
        (0..self.0.len()).map_while(|_| self.0.pop().ok()).fold(0, |all, bits| all | bits)
    }
}

/// The environment facts that the notification owner publishes to the
/// controller and the recording owners.
#[derive(Default)]
pub(super) struct EnvironmentSignals {
    pub(super) buffer: OnceLock<BufferEndpoint>,
    /// Pending `EnvironmentChange` bits for the standard input helper.
    pub(super) input: EnvironmentChecks,
    /// Pending `EnvironmentChange` bits for the elevated collector.
    pub(super) elevated: EnvironmentChecks,
    /// When Windows announced that the session ends.
    pub(super) session_end: OnceLock<SessionEnd>,
    pub(super) power: PowerChannels,
}

impl EnvironmentSignals {
    /// Publish environment changes to the standard and the elevated owner.
    fn publish(&self, bits: u32) -> bool {
        if bits == EnvironmentChange::Display.bit() && self.session_end.get().is_some() {
            return false;
        }
        self.input.send(bits);
        self.elevated.send(bits);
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
    assert_eq!(signals.input.take(), display);
    signals.publish(settings);
    assert_eq!(signals.elevated.take(), display | settings);
    assert_eq!(signals.input.take(), settings);
    assert_eq!(signals.elevated.take(), 0);

    let ending = EnvironmentChange::SessionEnding.bit();
    signals.publish(display);
    signals.publish(settings);
    signals.session_end.get_or_init(|| SessionEnd { started: Instant::now(), cutoff: Ok(QpcTick(5)) });
    signals.publish(ending);
    for pending in [&signals.input, &signals.elevated] {
        assert_eq!(EnvironmentChange::pending_checks(pending.take()), settings | ending);
    }
    assert!(!signals.publish(display));
    assert!(signals.publish(settings));
    for pending in [&signals.input, &signals.elevated] {
        assert_eq!(pending.take(), settings);
    }
}

/// One environment pause reason, delivered to the controller.
#[derive(Clone, Copy)]
pub(super) struct ReasonState {
    pub(super) reason: PauseReason,
    pub(super) observed: Option<QpcTick>,
    pub(super) suspend: Option<Instant>,
    /// The reason holds now.
    pub(super) active: bool,
}

#[cfg(test)]
#[test]
fn full_reason_queue_keeps_surviving_transitions_in_order() {
    let queue = concurrent_queue::ConcurrentQueue::bounded(2);
    for (tick, active) in [(10, true), (20, false), (30, true)] {
        let lost = queue.force_push(ReasonState { reason: PauseReason::Sleep, active, observed: Some(QpcTick(tick)), suspend: None }).ok().unwrap();
        let displaced = lost.map(|state| (state.active, state.observed));
        if tick == 30 {
            println!("PERF_PAUSE queue capacity=2 active={:?} observed={:?} depth={}",
                displaced.map(|(active, _)| active), displaced.and_then(|(_, tick)| tick.map(|qpc| qpc.0)), queue.len());
        }
        assert_eq!(displaced, (tick == 30).then_some((true, Some(QpcTick(10)))));
    }
    let resumed = queue.pop().unwrap();
    let suspended = queue.pop().unwrap();
    assert_eq!((resumed.active, resumed.observed), (false, Some(QpcTick(20))));
    assert_eq!((suspended.active, suspended.observed), (true, Some(QpcTick(30))));
    assert!(queue.is_empty());
}

fn pending_stop_limits(events: impl Iterator<Item = ReasonState>, cleanup: &mut Option<Instant>) -> Option<QpcTick> {
    events.filter(|event| event.active).filter_map(|event| {
        if let Some(deadline) = event.suspend {
            crate::util::keep_earlier(cleanup, SuspendMarks::cleanup_deadline(event.observed, deadline));
        }
        event.observed
    }).min()
}

pub(super) fn stop_admission_qpc(pending: Option<QpcTick>, opened: QpcTick, stopped: QpcTick) -> QpcTick {
    pending.map_or(stopped, |at| stopped.min(at.max(opened)))
}

#[cfg(test)]
#[test]
fn pending_suspend_preserves_the_first_cleanup_limit_even_without_qpc() {
    let early = Instant::now();
    let late = early + SUSPEND_BUDGET;
    let sleep = ReasonState { reason: PauseReason::Sleep, observed: None, active: true, suspend: Some(early) };
    let lock = ReasonState { reason: PauseReason::LockScreen, observed: Some(QpcTick(20)), active: true, suspend: None };
    let mut cleanup = Some(late);
    assert_eq!(pending_stop_limits([sleep, lock].into_iter(), &mut cleanup), Some(QpcTick(20)));
    assert_eq!(cleanup, Some(early));
    assert_eq!(pending_stop_limits([ReasonState { suspend: Some(late), ..sleep }].into_iter(), &mut cleanup), None);
    assert_eq!(cleanup, Some(early));
}

#[cfg(test)]
#[test]
fn pending_lock_closes_admission_before_stop() {
    let edge = |tick, active| ReasonState { reason: PauseReason::LockScreen,
        observed: Some(QpcTick(tick)), active, suspend: None };
    let cutoff = |events: Vec<ReasonState>| stop_admission_qpc(pending_stop_limits(events.into_iter(), &mut None), QpcTick(10), QpcTick(30));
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

// Native callbacks share the existing log sender through a weak reference.
// Detach counters remain concurrent, non-transactional samples.
#[cfg(feature = "dev-log")]
#[derive(Default)]
struct ReasonCounters {
    attempts: AtomicU64,
    accepted: AtomicU64,
    received: AtomicU64,
    closed: AtomicU64,
    evicted: AtomicU64,
    last_evicted: AtomicI64,
    missing_qpc: AtomicU64,
}

#[cfg(feature = "dev-log")]
impl ReasonState {
    fn index(self) -> usize {
        let base = match self.reason {
            PauseReason::Sleep => 0,
            PauseReason::LockScreen => 2,
            PauseReason::SecureDesktop => 4,
            _ => unreachable!(),
        };
        base + usize::from(self.active)
    }
}

struct Signals {
    #[cfg(feature = "dev-log")]
    log: crate::devlog::CallbackLog,
    #[cfg(feature = "dev-log")]
    counters: [ReasonCounters; 6],
    #[cfg(feature = "dev-log")]
    peak: AtomicU64,
    reasons: AtomicU32,
    transitions: concurrent_queue::ConcurrentQueue<ReasonState>,
    shared: Arc<EnvironmentSignals>,
    wake: Arc<screen_fix_native_observation::wake::WakeEvent>,
    pipeline: super::super::pipeline::Notify,
    /// Auto-reset wake for buffer work and completion.
    stop: Arc<WakeEvent>,
}

impl Signals {
    fn power(&self, suspended: bool, observed: Option<QpcTick>, started: Instant) -> bool {
        let event = self.shared.power.publish(suspended, observed, started,
            #[cfg(feature = "dev-log")] &self.log);
        self.publish_reason(SLEEP, suspended, Some(event))
    }

    fn reason(&self, bit: u32, active: bool) -> bool {
        self.publish_reason(bit, active, None)
    }

    fn publish_reason(&self, bit: u32, active: bool, power: Option<PowerEvent>) -> bool {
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
            let suspend = power.and_then(|event| event.deadline);
            let observed = power.map_or_else(|| clock::qpc().ok(), |event| event.observed);
            let state = ReasonState { reason, active, observed, suspend };
            #[cfg(feature = "dev-log")]
            let counters = &self.counters[state.index()];
            #[cfg(feature = "dev-log")]
            counters.attempts.fetch_add(1, Relaxed);
            let _result = self.transitions.force_push(state);
            #[cfg(feature = "dev-log")]
            match _result {
                Ok(lost) => {
                    counters.accepted.fetch_add(1, Relaxed);
                    let depth = if lost.is_some() { REASON_CAPACITY } else { self.transitions.len() };
                    self.peak.fetch_max(depth as u64, Relaxed);
                    if let Some(old) = lost {
                        let displaced = &self.counters[old.index()];
                        if let Some(tick) = old.observed {
                            displaced.last_evicted.store(tick.0, Relaxed);
                        } else {
                            displaced.missing_qpc.fetch_add(1, Relaxed);
                        }
                        let count = displaced.evicted.fetch_add(1, Release).wrapping_add(1);
                        let detected = clock::qpc().ok().map(|qpc| qpc.0);
                        self.log.dropped(format_args!("channel=environment_reasons receiver=controller event=drop reason={:?} active={} original_qpc={:?} detected_qpc={detected:?} lost_for_kind={count}",
                            old.reason, old.active, old.observed.map(|qpc| qpc.0)));
                    }
                }
                Err(_) => { counters.closed.fetch_add(1, Relaxed); }
            }
            self.shared.publish(EnvironmentChange::Session.bit());
            let _ = self.wake.set();
            self.pipeline.publish(super::super::pipeline::Event::Control);
        }
        changed
    }
}

impl Notifications {
    pub(super) fn spawn(
        shared: Arc<EnvironmentSignals>, wake: Arc<screen_fix_native_observation::wake::WakeEvent>, pipeline: super::super::pipeline::Notify,
    ) -> Result<(Self, Receiver<Result<(), CaptureError>>), CaptureError> {
        let stop = WakeEvent::new(false)
            .map_err(|error| window_error("Create the Windows notification stop event", error.raw_os_error()))?;
        let stop = Arc::new(stop);
        let (requests, incoming) = mpsc::sync_channel(1);
        shared.buffer.set(BufferEndpoint { requests, wake: stop.clone() })
            .map_err(|_| window_error("Attach the recording buffer twice", None))?;
        let signals = Arc::new(Signals {
            #[cfg(feature = "dev-log")]
            log: crate::devlog::CallbackLog::current(),
            #[cfg(feature = "dev-log")]
            counters: Default::default(),
            #[cfg(feature = "dev-log")]
            peak: AtomicU64::new(0),
            reasons: AtomicU32::new(0), transitions: concurrent_queue::ConcurrentQueue::bounded(REASON_CAPACITY), shared, wake, pipeline, stop });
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
                Err(error) => {
                    let _ = ready.try_send(Err(error));
                    let _ = owned.wake.set();
                    return;
                }
            };
            owned.reason(SECURE_DESKTOP, !on_input_desktop());
            let _ = ready.try_send(Ok(()));
            let _ = owned.wake.set();
            let mut next_poll = Instant::now() + DESKTOP_POLL;
            loop {
                if !owner.pump() { break; }
                let now = Instant::now();
                if now >= next_poll {
                    owned.reason(SECURE_DESKTOP, !on_input_desktop());
                    next_poll = now + DESKTOP_POLL;
                }
                let next_buffer = service_buffer();
                if owned.transitions.is_closed() { break; }
                let desktop = next_poll.saturating_duration_since(Instant::now());
                let timeout = next_buffer.map_or(desktop, |delay| delay.min(desktop));
                // Round up, so that less than a millisecond left does not spin.
                let timeout_ms = u32::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(u32::MAX);
                if owned.stop.wait_messages(timeout_ms).is_err() {
                    thread::park_timeout(PUMP_INTERVAL);
                }
                if owned.transitions.is_closed() { break; }
            }
        })).map_err(|error| window_error("Start the Windows notification owner", error.raw_os_error()))?;
        Ok((Self { signals, owner, _power: power }, initialized))
    }

    pub(super) fn next_reason(&self) -> Option<ReasonState> {
        let event = self.signals.transitions.pop().ok()?;
        #[cfg(feature = "dev-log")]
        {
            self.signals.counters[event.index()].received.fetch_add(1, Relaxed);
            let delivered = clock::qpc().ok();
            let age = delivered.zip(event.observed).and_then(|(end, start)| end.0.checked_sub(start.0));
            crate::devlog::devlog!("pause_delivery", "reason={:?} active={} observed={:?} delivered={delivered:?} age_ticks={age:?} depth={}",
                event.reason, event.active, event.observed, self.signals.transitions.len());
        }
        Some(event)
    }

    pub(super) fn pending_stop_limits(&self, cleanup: &mut Option<Instant>) -> Option<QpcTick> {
        let pending = self.signals.transitions.len();
        pending_stop_limits((0..pending).map_while(|_| self.next_reason()), cleanup)
    }

    pub(super) fn running(&self) -> bool { !self.owner.is_finished() }

    pub(super) fn finished(&self) {
        if self.signals.transitions.close() {
            // A failed set leaves the owner to see the closed inbox within DESKTOP_POLL.
            let _ = self.signals.stop.set();
            self.owner.thread().unpark();
        }
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        self.finished();
        #[cfg(feature = "dev-log")]
        crate::devlog::batch(|batch| {
            for (index, c) in self.signals.counters.iter().enumerate() {
                let reason = ["Sleep", "LockScreen", "SecureDesktop"][index / 2];
                let evicted = c.evicted.load(Acquire);
                let missing = c.missing_qpc.load(Relaxed);
                let last_known = (evicted > missing).then(|| c.last_evicted.load(Relaxed));
                crate::devlog::devlog!(batch; "pause_queue", "phase=detach reason={reason} active={} capacity={REASON_CAPACITY} initial=0 depth={} peak={} attempts={} accepted={} received={} closed={} merged=0 evicted={evicted} missing_qpc={missing} last_known_evicted_qpc={last_known:?}",
                    index % 2 == 1, self.signals.transitions.len(), self.signals.peak.load(Relaxed),
                    c.attempts.load(Relaxed), c.accepted.load(Relaxed), c.received.load(Relaxed), c.closed.load(Relaxed));
            }
        });
    }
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
    // Stamp the budget before reading QPC. The callback never waits for a
    // consumer. Optional FIFO loss records follow the direct deadlines.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if matches!(event, PBT_APMSUSPEND | PBT_APMRESUMEAUTOMATIC) {
            let started = Instant::now();
            signals.power(event == PBT_APMSUSPEND, clock::qpc().ok(), started);
        }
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
                let _ = signals.wake.set();
                signals.pipeline.publish(super::super::pipeline::Event::Control);
                let deadline = end.started + SESSION_END_BUDGET;
                let mut pending = MSG::default();
                let mut quit_code = None;
                while !signals.transitions.is_closed() && Instant::now() < deadline {
                    let next_buffer = service_buffer();
                    if signals.transitions.is_closed() { break; }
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
    worker.power().publish(true, None, Instant::now(),
        #[cfg(feature = "dev-log")] &crate::devlog::CallbackLog::current());
    assert_eq!(worker.begin_repair().unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    let facts = worker.lifecycle.lock();
    assert!(facts.repair.is_none());
    assert_eq!(facts.stop_deadline, stop);
}

#[cfg(test)]
fn test_signals() -> Signals {
    let wake = std::sync::Arc::new(screen_fix_native_observation::wake::WakeEvent::new(false).unwrap());
    Signals {
        #[cfg(feature = "dev-log")]
        log: crate::devlog::CallbackLog::current(),
        #[cfg(feature = "dev-log")]
        counters: Default::default(),
        #[cfg(feature = "dev-log")]
        peak: AtomicU64::new(0),
        reasons: AtomicU32::new(0),
        transitions: concurrent_queue::ConcurrentQueue::bounded(REASON_CAPACITY),
        shared: Arc::new(EnvironmentSignals::default()),
        wake,
        pipeline: Default::default(),
        stop: Arc::new(WakeEvent::new(false).unwrap()),
    }
}

#[cfg(test)]
#[test]
fn desktop_burst_keeps_only_the_surviving_reason_fifo() {
    use std::collections::BTreeSet;
    let mut valid = true;
    for case in ["lock", "unlock", "pair", "sleep"] {
        #[cfg(feature = "dev-log")]
        let (_log_scope, mut log) = crate::devlog::begin_attempt();
        let signals = test_signals();
        let mut applied = BTreeSet::new();
        if case == "unlock" {
            assert!(signals.reason(LOCK_SCREEN, true));
            let first = signals.transitions.pop().unwrap();
            assert!(first.active);
            applied.insert(first.reason);
        }
        let opened = clock::qpc().ok().expect("QPC required to check pause boundaries");
        if case == "sleep" {
            assert!(signals.power(true, Some(opened), Instant::now()));
        } else {
            assert!(signals.reason(LOCK_SCREEN, case != "unlock"));
            if case == "pair" { assert!(signals.reason(LOCK_SCREEN, false)); }
        }
        let latest = clock::qpc().ok().expect("QPC required to check pause boundaries");
        for _ in 0..REASON_CAPACITY / 2 {
            assert!(signals.reason(SECURE_DESKTOP, true));
            assert!(signals.reason(SECURE_DESKTOP, false));
        }
        let stopped = clock::qpc().ok().expect("QPC required to check pause boundaries");
        let source = signals.reasons.load(Acquire);
        let pending: Vec<_> = std::iter::from_fn(|| signals.transitions.pop().ok()).collect();
        let cutoff = stop_admission_qpc(pending_stop_limits(pending.iter().copied(), &mut None), opened, stopped);
        let required = if case == "sleep" { PauseReason::Sleep } else { PauseReason::LockScreen };
        let mut edge = None;
        for event in &pending {
            if event.reason == required && event.active == (case != "unlock") {
                edge = event.observed;
            }
            if event.active { applied.insert(event.reason); } else { applied.remove(&event.reason); }
        }
        let mut observed = 0;
        for (reason, bit) in [(PauseReason::LockScreen, LOCK_SCREEN), (PauseReason::Sleep, SLEEP),
            (PauseReason::SecureDesktop, SECURE_DESKTOP)] {
            if applied.contains(&reason) { observed |= bit; }
        }
        let expected = match case { "lock" => LOCK_SCREEN, "sleep" => SLEEP, _ => 0 };
        let survivor_state = if case == "unlock" { LOCK_SCREEN } else { 0 };
        let ordered = pending.len() == REASON_CAPACITY && pending.iter().enumerate().all(|(i, event)|
            event.reason == PauseReason::SecureDesktop && event.active == (i % 2 == 0)
                && event.observed.is_some_and(|tick| (latest..=stopped).contains(&tick)));
        let first = pending.first().and_then(|event| event.observed);
        println!("PERF_PAUSE burst case={case} expected={expected} source={source} applied={observed} pending={} opened={} latest={} edge={:?} cutoff={} stopped={} ordered={ordered}",
            pending.len(), opened.0, latest.0, edge.map(|v| v.0), cutoff.0, stopped.0);
        valid &= source == expected && observed == survivor_state && edge.is_none() && ordered && first == Some(cutoff);
        #[cfg(feature = "dev-log")]
        {
            for active in [case != "unlock", false].into_iter().take(if case == "pair" { 2 } else { 1 }) {
                let line = log.fixture_line().unwrap();
                assert!(line.contains(&format!("channel=environment_reasons receiver=controller event=drop reason={required:?} active={active} original_qpc=Some(")));
                assert!(line.contains(" detected_qpc=Some(") && line.ends_with("lost_for_kind=1"));
            }
            assert!(log.fixture_line().is_none());
        }
    }
    assert!(valid, "the owner must consume only survivors in FIFO order");
}

#[cfg(test)]
#[test]
fn normal_lock_pair_reaches_stop_in_original_order() {
    let signals = test_signals();
    let opened = clock::qpc().ok().unwrap();
    assert!(signals.reason(LOCK_SCREEN, true));
    assert!(!signals.reason(LOCK_SCREEN, true));
    assert!(signals.reason(LOCK_SCREEN, false));
    let stopped = clock::qpc().ok().unwrap();
    let lock = signals.transitions.pop().unwrap();
    let release = signals.transitions.pop().unwrap();
    assert!(signals.transitions.is_empty());
    assert_eq!((lock.reason, lock.active), (PauseReason::LockScreen, true));
    assert_eq!((release.reason, release.active), (PauseReason::LockScreen, false));
    let cutoff = stop_admission_qpc(pending_stop_limits([lock, release].into_iter(), &mut None), opened, stopped);
    assert_eq!(lock.observed, Some(cutoff));
    assert!(release.observed.is_some_and(|at| (cutoff..=stopped).contains(&at)));
    assert_eq!(signals.reasons.load(Acquire), 0);
    println!("PERF_PAUSE lock_pair accepted=2 duplicate=0 first_cutoff=true");
}

#[cfg(test)]
#[test]
fn repeated_sleep_keeps_first_deadline_and_latest_marks() {
    use super::super::pipeline::channel;
    let signals = test_signals();
    let power = &signals.shared.power;
    let mut local = PowerState::default();
    let mut watch = SuspendWatch::new(power.controller.receive(&mut local));
    let (first, initial) = power.watch_correction(CorrectionOwner::History, &mut PowerState::default());
    assert!(initial.is_none());
    let (install, mut installed) = channel::channel(Default::default());
    let (frames, mut received) = channel::channel(Default::default());
    power.watch_installation([install, frames]);
    let first_observed = Instant::now() - SUSPEND_BUDGET;
    let mut first_due = None;
    for (sequence, begin, end) in [(1, 10, 20), (2, 30, 40)] {
        let observed = if sequence == 1 { first_observed } else { Instant::now() };
        assert!(signals.power(true, Some(QpcTick(begin)), observed));
        let active = power.controller.receive(&mut local);
        if sequence == 1 {
            first_due = first.get().copied();
            assert_eq!(first_due, Some(first_observed + SUSPEND_BUDGET));
        }
        assert!(signals.power(false, Some(QpcTick(end)), Instant::now()));
        let resumed = power.controller.receive(&mut local);
        let pause = signals.transitions.pop().unwrap();
        let resume = signals.transitions.pop().unwrap();
        println!("PERF_PAUSE power sequence={} suspend={:?} resume={:?} first_deadline={}",
            resumed.sequence, pause.observed.map(|v| v.0), resume.observed.map(|v| v.0), first_due.is_some());
        assert_eq!(active, SuspendMarks { sequence, suspend: Some(QpcTick(begin)), resume: None });
        assert_eq!(resumed, SuspendMarks { resume: Some(QpcTick(end)), ..active });
        assert!(watch.slept(active) && !watch.slept(resumed));
        assert!(pause.active && !resume.active);
        assert_eq!((pause.suspend, pause.observed, resume.observed), (Some(observed + SUSPEND_BUDGET), active.suspend, resumed.resume));
        assert_eq!(signals.reasons.load(Acquire), 0);
        assert_eq!(first.get().copied(), first_due);
    }
    let deadline = first_due.unwrap();
    assert_eq!(installed.try_recv().unwrap(), deadline);
    assert_eq!(received.try_recv().unwrap(), deadline);
}

#[cfg(test)]
#[test]
fn power_loss_keeps_first_deadline_and_only_survivors() {
    use super::super::pipeline::channel::CAPACITY;
    #[cfg(feature = "dev-log")]
    let (_log_scope, mut log) = crate::devlog::begin_attempt();
    let signals = test_signals();
    let power = &signals.shared.power;
    let mut controller = PowerState::default();
    let (first, _) = power.watch_correction(CorrectionOwner::Video, &mut PowerState::default());
    let start = Instant::now() - SUSPEND_BUDGET;
    for n in 0..=CAPACITY {
        let tick = (n != 0).then_some(QpcTick(n as i64));
        assert!(signals.power(n % 2 == 0, tick, if n == 0 { start } else { Instant::now() }));
        power.controller.receive(&mut controller);
    }
    assert_eq!(first.get(), Some(&start));
    let mut delayed = PowerState::default();
    let first_retained = power.frames.events.pop().unwrap();
    delayed.apply(first_retained);
    assert_eq!(delayed.marks, SuspendMarks { sequence: 1, suspend: None, resume: Some(QpcTick(1)) });
    assert_eq!(power.frames.receive(&mut delayed), controller.marks);
    assert_eq!(delayed.marks.sequence, 1 + CAPACITY as u64 / 2);
    assert_eq!(delayed.marks.suspend, Some(QpcTick(CAPACITY as i64)));
    assert!(delayed.marks.resume.is_none());
    #[cfg(feature = "dev-log")]
    {
        let lines: Vec<_> = std::iter::from_fn(|| log.fixture_line()).collect();
        for name in ["history", "video_repair", "png_repair", "final", "input", "selector", "frames", "stills"] {
            let prefix = format!("channel=power receiver={name} monitor=None event=drop kind=suspend sequence=1 original_qpc=None detected_qpc=Some(");
            assert_eq!(lines.iter().filter(|line| line.contains(&prefix) && line.ends_with("lost=1")).count(), 1);
        }
        assert_eq!(lines.len(), 8);
    }
    println!("PERF_PAUSE power_loss capacity={CAPACITY} sequence={} missing_first=true first_preserved=true", delayed.marks.sequence);
}

#[cfg(test)]
#[test]
fn late_power_reader_keeps_original_deadline_and_unknown_resume() {
    let power = PowerChannels::new([MonitorId(1), MonitorId(2)].into_iter());
    let started = Instant::now() - SUSPEND_BUDGET;
    let tick = clock::qpc().ok().unwrap();
    power.publish(true, Some(tick), started, #[cfg(feature = "dev-log")] &Default::default());
    power.publish(false, None, Instant::now(), #[cfg(feature = "dev-log")] &Default::default());
    let mut local = PowerState::default();
    let (_, initial) = power.watch_correction(CorrectionOwner::Png, &mut local);
    assert!(initial.is_some_and(|at| at <= started + SUSPEND_BUDGET));
    assert_eq!(local.marks, SuspendMarks { sequence: 1, suspend: Some(tick), resume: None });
    let (_, second) = power.watch_correction(CorrectionOwner::Png, &mut local);
    assert!(second.is_some_and(|at| at <= started + SUSPEND_BUDGET));
    for id in [MonitorId(1), MonitorId(2)] {
        for video in [false, true] {
            let mut receiver = power.monitor(id, video).unwrap();
            assert_eq!(receiver.receive(), local.marks);
            assert_eq!(receiver.receive(), local.marks);
        }
    }
    // A concurrent callback may enqueue an older notification last.
    let mut reordered = PowerState::default();
    reordered.apply(PowerEvent { sequence: 2, observed: Some(QpcTick(40)), deadline: None });
    reordered.apply(PowerEvent { sequence: 2, observed: Some(QpcTick(30)), deadline: Some(started) });
    reordered.apply(PowerEvent { sequence: 1, observed: Some(QpcTick(20)), deadline: None });
    assert_eq!(reordered.marks, SuspendMarks { sequence: 2, suspend: Some(QpcTick(30)), resume: Some(QpcTick(40)) });
    println!("PERF_PAUSE power_late expired=true unknown_resume=true receivers=4");
}
