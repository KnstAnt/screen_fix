//! Out-of-context notifications stay on their installing threads. A callback
//! filters, stamps and copies into a fixed-size thread-owned ring.

use std::{
    cell::{Cell, RefCell, UnsafeCell},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering::{Acquire, Release}},
    },
    thread::JoinHandle,
};

use concurrent_queue::ConcurrentQueue;

use windows_sys::{
    Win32::{
        Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Performance::QueryPerformanceCounter},
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            WindowsAndMessaging::*,
        },
    },
    w,
};

use screen_fix_protocol::{MessageTickMs, QpcTick, WindowId};

use crate::{fifo, LossCounter, LossSpan, wake::WakeEvent, owner::{self, StartupError}};

pub use screen_fix_protocol::ipc::elevated::WindowNotice as Notice;

/// The ordinary authorization consumer. Called on the foreground owner, outside
/// Windows callbacks. Must not perform enrichment, filesystem IO or long/native
/// waits. The observer remains local to the buffer thread.
pub trait ForegroundObserver {
    fn notice(&self, notice: &mut Notice);
    /// Native observation failure before delivery. Excludes later receipt FIFO eviction.
    fn source_lost(&self, span: LossSpan);
    fn closed(&self, exit: ForegroundExit);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForegroundExit { Stopped, Unexpected }

#[derive(Debug)]
pub enum StartError {
    Spawn(std::io::Error),
    StartupTimeout,
    HookRegistration,
    HiddenWindowModule,
    HiddenWindowClass,
    HiddenWindowCreation,
}

const RING_LENGTH: usize = 512;
const QUEUE_LENGTH: usize = 10;
/// The longest idle wait between two progress updates of a loop.
const IDLE_WAIT_MS: u32 = 5;

const EMPTY: Notice = Notice {
    event: 0, window: WindowId(0), object: 0, thread: 0,
    timing: None, source_tick: None, receipt: QpcTick(0),
};

struct Pending {
    notices: [Notice; RING_LENGTH],
    used: usize,
    head: usize,
    overflow: Option<LossSpan>,
    /// Callback could not obtain a receipt timestamp.
    lost: Option<LossSpan>,
}

impl Pending {
    fn new() -> Self {
        Self { notices: [EMPTY; RING_LENGTH], used: 0, head: 0, overflow: None, lost: None }
    }

    fn push(&mut self, notice: Notice) {
        let slot = if self.used == RING_LENGTH {
            let oldest = self.head;
            let lost = self.notices[oldest].receipt;
            match &mut self.overflow {
                Some(span) => span.note(lost),
                None => self.overflow = Some(LossSpan::at(lost)),
            }
            self.head = (oldest + 1) % RING_LENGTH;
            oldest
        } else {
            self.used += 1;
            self.used - 1
        };
        self.notices[slot] = notice;
    }
}

thread_local! {
    static BUFFER_DISPLAY: RefCell<Option<DisplayNotices>> = const { RefCell::new(None) };
    static LOCAL_CONTEXT: Cell<*mut Pending> = const { Cell::new(null_mut()) };
    static ACTIVE: Cell<*mut Pending> = const { Cell::new(null_mut()) };
}

/// The stack allocation outlives both the registration and all dispatch on
/// the installing thread. The pointer is cleared after unhook, before drop.
struct Binding;

impl Binding {
    fn install(pending: &UnsafeCell<Pending>) -> Self {
        ACTIVE.with(|active| active.set(pending.get()));
        Self
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.set(null_mut()));
    }
}

#[derive(Clone, Copy)]
enum Loop {
    Main,
    Locations,
    Foreground,
}

/// Native window and location subscriptions for independent capture scopes.
pub struct Notifications {
    stop: Arc<AtomicBool>,
    lost: Arc<LossCounter>,
    main: Option<JoinHandle<()>>,
    locations: Option<JoinHandle<()>>,
    threads: [u32; 2],
    progress: Arc<[AtomicI64; 2]>,
    notices: Arc<ConcurrentQueue<Notice>>,
}

// A pass ends on the first empty read or after one FIFO capacity.
// Leave every unread notice in the producer's queue until the next request.
fn drain_notices(queue: &ConcurrentQueue<Notice>) -> impl Iterator<Item = Notice> + '_ {
    std::iter::from_fn(|| queue.pop().ok()).take(QUEUE_LENGTH)
}

impl Notifications {
    pub fn start() -> Result<Self, StartError> { Self::open(false) }
    pub fn start_scoped() -> Result<Self, StartError> { Self::open(true) }

    fn open(scoped: bool) -> Result<Self, StartError> {
        let notices = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let send = Arc::clone(&notices);
        let stop = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(LossCounter::default());
        let progress = Arc::new([const { AtomicI64::new(0) }; 2]);
        let main_loss = lost.clone();
        let location_loss = lost.clone();
        let (main, main_thread) = start(false, Arc::clone(&stop), move |span| main_loss.note(span),
            LoopWait::Progress(progress.clone()), send.clone(), scoped)?;
        let (locations, locations_thread) = match start(true, Arc::clone(&stop), move |span| location_loss.note(span),
            LoopWait::Progress(progress.clone()), send, scoped) {
            Ok(worker) => worker,
            Err(error) => {
                stop.store(true, Release);
                wake(main_thread);
                if scoped { let _ = main.join(); }
                return Err(error);
            }
        };
        Ok(Self { stop, lost, main: Some(main), locations: Some(locations),
            threads: [main_thread, locations_thread], progress, notices })
    }

    pub fn drain(&self) -> impl Iterator<Item = Notice> + '_ {
        drain_notices(&self.notices)
    }

    /// Lost notices since the last drain.
    pub fn take_loss(&self) -> Option<LossSpan> {
        self.lost.take()
    }

    pub fn running(&self) -> bool {
        self.main.as_ref().is_some_and(|owner| !owner.is_finished())
            && self.locations.as_ref().is_some_and(|owner| !owner.is_finished())
    }

    /// Progress shared by the independent window and location loops.
    pub fn before_qpc(&self) -> QpcTick {
        QpcTick(self.progress[0].load(Acquire).min(self.progress[1].load(Acquire)))
    }

    fn request_stop(&self) {
        self.stop.store(true, Release);
        for thread in self.threads {
            if thread != 0 { wake(thread); }
        }
    }

    /// End native producers while preserving accepted notices for a final drain.
    /// A caller must drain after this succeeds before discarding the receiver.
    pub fn stop_producers(&mut self) -> bool {
        self.request_stop();
        let main = self.main.take().is_none_or(|owner| owner.join().is_ok());
        let locations = self.locations.take().is_none_or(|owner| owner.join().is_ok());
        main && locations
    }

    pub fn join(mut self) -> bool { self.stop_producers() }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        self.request_stop();
        self.notices.close();
    }
}

struct ContextRing(Box<UnsafeCell<Pending>>);
impl Drop for ContextRing {
    fn drop(&mut self) { LOCAL_CONTEXT.with(|slot| slot.set(null_mut())); }
}

/// Enrichment hooks scoped to the input session on the capture-buffer thread.
pub struct BufferContext {
    hooks: Option<Hooks>,
    pending: ContextRing,
    notices: Arc<ConcurrentQueue<Notice>>,
    lost: LossCounter,
    location_losses: fifo::Receiver<LossSpan>,
    stop: Arc<AtomicBool>,
    locations: JoinHandle<()>,
    stop_wake: Arc<WakeEvent>,
}

// Zero means the callback could not read QPC. Count the loss without
// moving a known interval back to zero, as in LossCounter::note.
fn merge_location_loss(new: &mut LossSpan, mut old: LossSpan) {
    if new.first.0 == 0 { new.first = old.first; }
    if old.first.0 == 0 { old.first = new.first; }
    new.merge(old);
}

impl BufferContext {
    pub fn open() -> Result<Self, StartError> {
        let pending = Box::new(UnsafeCell::new(Pending::new()));
        let notices = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        // Count and QPC bounds must cross the thread boundary together.
        let (location_loss, location_losses) = fifo::channel_with_capacity(Default::default(), 1);
        let stop = Arc::new(AtomicBool::new(false));
        // Install only on the main recorder's existing foreground/message owner.
        if ACTIVE.with(Cell::get).is_null() || !LOCAL_CONTEXT.with(Cell::get).is_null() {
            return Err(StartError::HookRegistration);
        }
        LOCAL_CONTEXT.with(|slot| slot.set(pending.get()));
        let pending = ContextRing(pending);
        let hooks = Hooks::open(Loop::Main, true, false)?;
        let stop_wake = Arc::new(WakeEvent::new(false).map_err(StartError::Spawn)?);
        let (locations, _) = start(true, stop.clone(), move |span| location_loss.send(span),
            LoopWait::Messages(stop_wake.clone()), notices.clone(), false)?;
        Ok(Self { hooks: Some(hooks), pending, notices, lost: LossCounter::default(), location_losses, stop, locations, stop_wake })
    }

    pub fn drain(&self) -> impl Iterator<Item = Notice> + '_ {
        flush_pending(&self.pending.0, &self.notices, &|span| self.lost.note(span), None);
        drain_notices(&self.notices)
    }

    pub fn take_loss(&mut self) -> Option<LossSpan> {
        flush_pending(&self.pending.0, &self.notices, &|span| self.lost.note(span), None);
        if let Ok(span) = self.location_losses.try_recv() { self.lost.note(span); }
        self.lost.take()
    }
    pub fn running(&self) -> bool { !self.locations.is_finished() }

    /// Keep both receive paths alive through the location loop's FinalDrain.
    pub fn request_stop(&mut self) {
        if self.hooks.is_none() { return; }
        self.stop.store(true, Release);
        let _ = self.stop_wake.set();
        drop(self.hooks.take());
        LOCAL_CONTEXT.with(|slot| slot.set(null_mut()));
    }
}

impl Drop for BufferContext {
    fn drop(&mut self) {
        self.request_stop();
        self.notices.close();
    }
}

/// Only receipt delivery is shared. Dropping Context cannot unsubscribe the
/// foreground owner; its recording owner ends the subscription explicitly.
pub struct ForegroundInbox(Arc<ForegroundReceipts>, std::marker::PhantomData<Cell<()>>);

struct ForegroundReceipts {
    notices: Arc<ConcurrentQueue<Notice>>,
    lost: Arc<LossCounter>,
    alive: AtomicBool,
}

/// The buffer window delivers display notices directly into the Context receipt FIFO.
struct DisplayNotices {
    notices: Arc<ConcurrentQueue<Notice>>,
    lost: Arc<LossCounter>,
}

impl DisplayNotices {
    fn received(&self, window: WindowId, receipt: Option<QpcTick>) {
        let Some(receipt) = receipt else {
            self.lost.note(LossSpan::at(QpcTick(0)));
            return;
        };
        let notice = Notice { event: DISPLAY_CHANGE, window, object: 0, thread: 0, timing: None, source_tick: None, receipt };
        let _ = self.notices.force_push(notice);
    }
}

impl ForegroundInbox {
    pub fn drain(&self) -> impl Iterator<Item = Notice> + '_ {
        drain_notices(&self.0.notices)
    }
    pub fn take_loss(&self) -> Option<LossSpan> {
        self.0.lost.take()
    }
    pub fn running(&self) -> bool { self.0.alive.load(Acquire) }
}

struct ObservedForeground<T: ?Sized> {
    observer: Arc<T>,
    receipts: Arc<ForegroundReceipts>,
}
impl<T: ForegroundObserver + ?Sized> ForegroundObserver for ObservedForeground<T> {
    fn notice(&self, notice: &mut Notice) {
        if notice.event != EVENT_OBJECT_FOCUS { self.observer.notice(notice); }
    }
    fn source_lost(&self, span: LossSpan) { self.observer.source_lost(span); }
    fn closed(&self, exit: ForegroundExit) {
        struct Ended<'a>(&'a ForegroundReceipts);
        impl Drop for Ended<'_> {
            fn drop(&mut self) { self.0.alive.store(false, Release); }
        }
        let _ended = Ended(&self.receipts);
        // Even a panicking observer must not leave the inbox reporting alive.
        self.observer.closed(exit);
    }
}

/// Construct thread-local input state on the same thread that owns the hooks.
pub type BufferStep = Box<dyn FnMut() -> Option<std::time::Duration>>;
pub type BufferService = Box<dyn FnOnce() -> (Arc<dyn ForegroundObserver>, BufferStep) + Send>;

/// Foreground hooks installed on the caller's existing Windows message loop.
pub struct BufferForeground {
    hooks: Option<Hooks>,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
    _binding: Binding,
    pending: Box<UnsafeCell<Pending>>,
    send: Arc<ConcurrentQueue<Notice>>,
    lost: Arc<LossCounter>,
    observer: Arc<dyn ForegroundObserver>,
    orderly: bool,
}

impl BufferForeground {
    pub fn open(observer: Arc<dyn ForegroundObserver>) -> Result<(Self, ForegroundInbox), StartError> {
        if !ACTIVE.with(Cell::get).is_null() { return Err(StartError::HookRegistration); }
        let pending = Box::new(UnsafeCell::new(Pending::new()));
        let binding = Binding::install(&pending);
        let lost = Arc::new(LossCounter::default());
        let send = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let inbox = ForegroundInbox(Arc::new(ForegroundReceipts {
            notices: send.clone(), lost: lost.clone(), alive: AtomicBool::new(true),
        }), Default::default());
        let observer = Arc::new(ObservedForeground { observer, receipts: inbox.0.clone() });
        let hooks = Hooks::open(Loop::Foreground, true, true)?;
        BUFFER_DISPLAY.with(|target| *target.borrow_mut() = Some(DisplayNotices { notices: send.clone(), lost: lost.clone() }));
        Ok((Self { hooks: Some(hooks), _local: Default::default(), _binding: binding, pending, send, lost, observer, orderly: false }, inbox))
    }

    pub fn flush(&self) {
        flush_pending(&self.pending, &self.send, &|span| self.lost.note(span), Some(&self.observer));
    }

    pub fn finish(mut self) { self.orderly = true; }
}

impl Drop for BufferForeground {
    fn drop(&mut self) {
        BUFFER_DISPLAY.with(|target| target.borrow_mut().take());
        drop(self.hooks.take());
        // A failed final delivery must still close the inbox as unexpected.
        struct ObserverClosed<'a> { observer: &'a dyn ForegroundObserver, exit: ForegroundExit }
        impl Drop for ObserverClosed<'_> {
            fn drop(&mut self) { self.observer.closed(self.exit); }
        }
        let mut closed = ObserverClosed { observer: self.observer.as_ref(), exit: ForegroundExit::Unexpected };
        self.flush();
        if self.orderly { closed.exit = ForegroundExit::Stopped; }
    }
}

/// End a loop's idle wait, so that it observes a stop request at once. After
/// the loop thread ended, the post fails, or reaches a thread that reused the
/// ID, where `WM_NULL` does nothing.
fn wake(thread: u32) {
    unsafe { PostThreadMessageW(thread, WM_NULL, 0, 0) };
}

/// Detach the callback ring before calling the Rust observer. Even a reentrant
/// observer cannot alias the pending ring through a live mutable reference.
fn flush_pending(storage: &UnsafeCell<Pending>, send: &ConcurrentQueue<Notice>, lost: &dyn Fn(LossSpan),
    observer: Option<&Arc<dyn ForegroundObserver>>) {
    // Only the installing thread touches this ring. Release the borrow before
    // delivering callbacks, which can reenter and enqueue the next batch.
    let pending = {
        let ring = unsafe { &mut *storage.get() };
        if ring.used == 0 && ring.lost.is_none() && ring.overflow.is_none() { return; }
        std::mem::replace(ring, Pending::new())
    };
    // Publish a single count and interval for this callback batch. The policy
    // observer also needs the original unknown timestamp when QPC failed.
    match (pending.lost, pending.overflow) {
        (Some(mut span), Some(overflow)) => {
            merge_location_loss(&mut span, overflow);
            lost(span);
        }
        (Some(span), None) | (None, Some(span)) => lost(span),
        (None, None) => {}
    }
    if let Some(observer) = observer {
        for span in pending.lost.into_iter().chain(pending.overflow) {
            observer.source_lost(span);
        }
    }
    let (wrapped, tail) = pending.notices[..pending.used].split_at(pending.head);
    for mut notice in tail.iter().chain(wrapped).copied() {
        // Attach the policy's projection to this exact item before enqueueing.
        if let Some(observer) = observer { observer.notice(&mut notice); }
        let _ = send.force_push(notice);
    }
}

enum LoopWait {
    Progress(Arc<[AtomicI64; 2]>),
    Messages(Arc<WakeEvent>),
}

/// Start a loop thread; returns its owner and its thread ID.
fn start(
    locations: bool, stop: Arc<AtomicBool>, lost: impl Fn(LossSpan) + Send + 'static, wait: LoopWait,
    send: Arc<ConcurrentQueue<Notice>>, scoped: bool,
) -> Result<(JoinHandle<()>, u32), StartError> {
    let name = if locations { "context-location" } else { "context-window" };
    let worker_stop = Arc::clone(&stop);
    // A loop that has not reported ready observes the stop flag before its first wait.
    let failure_wake = match &wait { LoopWait::Messages(wake) => Some(wake.clone()), LoopWait::Progress(_) => None };
    let on_failure = || {
        stop.store(true, Release);
        if let Some(wake) = &failure_wake { let _ = wake.set(); }
    };
    let started = owner::spawn(name, scoped, on_failure, move |ready| {
        let storage = UnsafeCell::new(Pending::new());
        let _binding = Binding::install(&storage);
        struct FinalDrain<'a> {
            storage: &'a UnsafeCell<Pending>, send: &'a ConcurrentQueue<Notice>, lost: &'a dyn Fn(LossSpan),
        }
        impl Drop for FinalDrain<'_> {
            fn drop(&mut self) { flush_pending(self.storage, self.send, self.lost, None); }
        }
        // Declared before hooks: unsubscribe first, then drain accepted callbacks,
        // then clear TLS. This also covers WM_QUIT and failed waits.
        let _final_drain = FinalDrain { storage: &storage, send: &send, lost: &lost };
        let hooks = Hooks::open(if locations { Loop::Locations } else { Loop::Main }, false, false);
        let window = if locations { Ok(None) } else { HiddenWindow::open().map(Some) };
        let (_hooks, _window) = match hooks.and_then(|hooks| window.map(|window| (hooks, window))) {
            Ok(owners) => owners,
            Err(error) => {
                ready.fail(error);
                return;
            }
        };
        // Ensure that a message queue exists before revealing the thread ID.
        let mut message = MSG::default();
        unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE) };
        if !ready.ready(()) {
            return;
        }
        while !worker_stop.load(Acquire) {
            let mut before = 0;
            if matches!(&wait, LoopWait::Progress(_)) && unsafe { QueryPerformanceCounter(&mut before) } == 0 { return; }
            let mut exhausted = false;
            let mut busy = false;
            for _ in 0..128 {
                if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 {
                    exhausted = true;
                    break;
                }
                if message.message == WM_QUIT {
                    return;
                }
                busy = true;
                unsafe { DispatchMessageW(&message) };
            }
            flush_pending(&storage, &send, &lost, None);
            if exhausted && let LoopWait::Progress(progress) = &wait {
                progress[usize::from(locations)].store(before, Release);
            }
            if !busy {
                // Wait for new messages, a stop wake or the next progress update.
                if let LoopWait::Messages(wake) = &wait {
                    if wake.wait_messages(u32::MAX).is_err() { return; }
                } else if unsafe { MsgWaitForMultipleObjectsEx(0, null(), IDLE_WAIT_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
                    == windows_sys::Win32::Foundation::WAIT_FAILED { return; }
            }
        }
    });
    match started {
        Ok((worker, ())) => Ok((worker.handle, worker.thread_id)),
        Err(StartupError::Spawn(error)) => Err(StartError::Spawn(error)),
        Err(StartupError::Failed(error)) => Err(error),
        Err(StartupError::Timeout) => Err(StartError::StartupTimeout),
    }
}

struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    fn open(kind: Loop, split_foreground: bool, desktop_subscribed: bool) -> Result<Self, StartError> {
        const MAIN: &[(u32, u32)] = &[
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MENUSTART, EVENT_SYSTEM_MENUPOPUPEND),
            (EVENT_SYSTEM_CAPTURESTART, EVENT_SYSTEM_CAPTUREEND),
            (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_DIALOGSTART, EVENT_SYSTEM_DIALOGEND),
            (EVENT_SYSTEM_SWITCHSTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS),
            (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_IME_SHOW, EVENT_OBJECT_IME_CHANGE),
        ];
        const LOCATION: &[(u32, u32)] = &[(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE)];
        const FOREGROUND: &[(u32, u32)] = &[
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
            (EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS),
        ];
        let pairs = match kind { Loop::Main => MAIN, Loop::Locations => LOCATION, Loop::Foreground => FOREGROUND };
        let mut hooks = Self(Vec::with_capacity(pairs.len()));
        for &(from, to) in pairs {
            if desktop_subscribed && from == EVENT_SYSTEM_DESKTOPSWITCH { continue; }
            if split_foreground && matches!(kind, Loop::Main)
                && matches!(from, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH | EVENT_OBJECT_FOCUS) { continue; }
            let flags = if matches!(kind, Loop::Foreground) && from != EVENT_OBJECT_FOCUS { WINEVENT_OUTOFCONTEXT }
                else { WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS };
            let hook = unsafe {
                SetWinEventHook(from, to, null_mut(), Some(on_event), 0, 0,
                    flags)
            };
            if hook.is_null() {
                return Err(StartError::HookRegistration);
            }
            hooks.0.push(hook);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for &hook in &self.0 {
            unsafe { UnhookWinEvent(hook) };
        }
    }
}

unsafe extern "system" fn on_event(
    _: HWINEVENTHOOK, event: u32, window: HWND, object: i32, child: i32, thread: u32, tick: u32,
) {
    let window_object = OBJID_WINDOW as i32;
    let caret_object = OBJID_CARET as i32;
    let cursor_object = OBJID_CURSOR as i32;
    // Window-object kinds are kept only for top-level windows, so child
    // windows never use ring capacity (CTX-1). GetAncestor does not block.
    // A destroyed window has no ancestry left to check.
    let top_level = || unsafe { GetAncestor(window, GA_ROOT) } == window;
    let keep = match event {
        EVENT_OBJECT_LOCATIONCHANGE | EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE => child == 0
            && (object == caret_object || object == window_object && top_level()),
        EVENT_OBJECT_DESTROY => child == 0 && object == window_object,
        EVENT_OBJECT_NAMECHANGE => child == 0 && (object == cursor_object || object == window_object && top_level()),
        _ => true,
    };
    if keep {
        let _ = std::panic::catch_unwind(|| enqueue(event, window, object, thread, Some(MessageTickMs(tick))));
    }
}

fn enqueue(event: u32, window: HWND, object: i32, thread: u32, source_tick: Option<MessageTickMs>) {
    let mut qpc = 0;
    let have_stamp = unsafe { QueryPerformanceCounter(&mut qpc) } != 0;
    let _ = ACTIVE.try_with(|active| {
        // The installing thread owns this memory. No dispatching API is
        // called while the callback touches it and no reference is retained.
        let local = LOCAL_CONTEXT.with(Cell::get);
        let foreground = matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH | EVENT_OBJECT_FOCUS);
        let ring = if foreground || local.is_null() { active.get() } else { local };
        let Some(pending) = (unsafe { ring.as_mut() }) else { return };
        if !have_stamp {
            match &mut pending.lost {
                Some(span) => span.note(QpcTick(qpc)),
                None => pending.lost = Some(LossSpan::at(QpcTick(qpc))),
            }
            return;
        }
        pending.push(Notice {
            event, window: WindowId(window as usize as u64), object, thread, timing: None, source_tick, receipt: QpcTick(qpc),
        });
    });
}

pub const DISPLAY_CHANGE: u32 = 0x1_0000 + WM_DISPLAYCHANGE;
pub const SETTINGS_CHANGE: u32 = 0x1_0000 + WM_SETTINGCHANGE;

struct HiddenWindow(HWND);

impl HiddenWindow {
    fn open() -> Result<Self, StartError> {
        let name = w!("ScreenFixContextNotifications");
        let module = unsafe { GetModuleHandleW(null()) };
        if module.is_null() {
            return Err(StartError::HiddenWindowModule);
        }
        let class = WNDCLASSW {
            hInstance: module, lpszClassName: name, lpfnWndProc: Some(window_proc), ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS {
            return Err(StartError::HiddenWindowClass);
        }
        let hwnd = unsafe { CreateWindowExW(0, name, null(), WS_POPUP, 0, 0, 0, 0,
            null_mut(), null_mut(), module, null()) };
        if hwnd.is_null() {
            return Err(StartError::HiddenWindowCreation);
        }
        Ok(Self(hwnd))
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

/// Receipts from the shared top-level window and its desktop-switch hook.
pub fn buffer_window_message(window: WindowId, message: u32) {
    if message == WM_DISPLAYCHANGE {
        BUFFER_DISPLAY.with(|target| {
            if let Some(target) = target.borrow().as_ref() {
                let mut ticks = 0;
                let stamp = (unsafe { QueryPerformanceCounter(&mut ticks) } != 0).then_some(QpcTick(ticks));
                target.received(window, stamp);
            }
        });
    } else if message == WM_SETTINGCHANGE && !LOCAL_CONTEXT.with(Cell::get).is_null() {
        enqueue(SETTINGS_CHANGE, window.0 as HWND, 0, 0, None);
    }
}

pub fn buffer_desktop_switch(window: WindowId, object: i32, thread: u32, tick: u32) {
    if !ACTIVE.with(Cell::get).is_null() {
        enqueue(EVENT_SYSTEM_DESKTOPSWITCH, window.0 as HWND, object, thread, Some(MessageTickMs(tick)));
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let event = match message {
        WM_DISPLAYCHANGE => DISPLAY_CHANGE,
        WM_SETTINGCHANGE => SETTINGS_CHANGE,
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    };
    let _ = std::panic::catch_unwind(|| enqueue(event, hwnd, 0, 0, None));
    0
}


#[cfg(test)]
mod foreground_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn foreground_callback_retains_the_intermediate_window_and_source_ticks() {
        let storage = UnsafeCell::new(Pending::new());
        let binding = Binding::install(&storage);
        for (window, tick) in [(1_usize, 10), (2, 11), (1, 12)] {
            unsafe { on_event(std::ptr::null_mut(), EVENT_SYSTEM_FOREGROUND, window as HWND, 0, 0, 7, tick); }
        }
        let pending = unsafe { &*storage.get() };
        assert_eq!(pending.used, 3);
        assert_eq!(pending.notices[..3].iter().map(|n| n.window.0).collect::<Vec<_>>(), vec![1, 2, 1]);
        assert_eq!(pending.notices[..3].iter().map(|n| n.source_tick).collect::<Vec<_>>(),
            vec![Some(MessageTickMs(10)), Some(MessageTickMs(11)), Some(MessageTickMs(12))]);
        drop(binding);
        assert!(ACTIVE.with(|active| active.get().is_null()));
    }

    #[derive(Default)]
    struct Observer { closed: Cell<Option<ForegroundExit>> }
    impl ForegroundObserver for Observer {
        fn notice(&self, _: &mut Notice) {}
        fn source_lost(&self, _: LossSpan) {}
        fn closed(&self, exit: ForegroundExit) { assert_eq!(self.closed.replace(Some(exit)), None); }
    }

    fn local_foreground(observer: Arc<dyn ForegroundObserver>) -> (BufferForeground, ForegroundInbox) {
        let pending = Box::new(UnsafeCell::new(Pending::new()));
        let binding = Binding::install(&pending);
        let lost = Arc::new(LossCounter::default());
        let send = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let receipts = Arc::new(ForegroundReceipts { notices: send.clone(), lost: lost.clone(), alive: AtomicBool::new(true) });
        let inbox = ForegroundInbox(receipts.clone(), Default::default());
        let observer = Arc::new(ObservedForeground { observer, receipts });
        (BufferForeground { hooks: None, _local: Default::default(), _binding: binding, pending,
            send, lost, observer, orderly: false }, inbox)
    }

    #[test]
    fn r17_winevent_direct_foreground_final_drain() {
        let observer = Arc::new(Observer::default());
        let (mut owner, inbox) = local_foreground(observer.clone());
        for id in 1..=4 {
            owner.pending.get_mut().push(Notice { window: WindowId(id), receipt: QpcTick(50),
                event: EVENT_SYSTEM_FOREGROUND, ..EMPTY });
            if id == 2 { owner.flush(); }
        }
        owner.finish();
        assert_eq!(observer.closed.get(), Some(ForegroundExit::Stopped));
        assert!(!inbox.running());
        assert_eq!(inbox.drain().map(|n| n.window.0).collect::<Vec<_>>(), [1,2,3,4]);
        assert!(inbox.drain().next().is_none());
    }

    #[test]
    fn r17_winevent_same_tick_delivery_and_eviction() {
        #[derive(Default)]
        struct Seen(RefCell<Vec<Notice>>);
        impl ForegroundObserver for Seen {
            fn notice(&self, n: &mut Notice) {
                if n.source_tick.is_some() {
                    let lo = QpcTick(n.window.0 as i64);
                    n.timing = Some(screen_fix_protocol::ipc::elevated::WindowTiming {
                        anchor: None, interval: Some((lo, n.receipt)),
                    });
                }
                self.0.borrow_mut().push(*n);
            }
            fn source_lost(&self, _: LossSpan) { panic!("no native ring overflow"); }
            fn closed(&self, _: ForegroundExit) {}
        }
        let seen = Arc::new(Seen::default());
        let (mut owner, inbox) = local_foreground(seen.clone());
        // Equal source ticks AND equal receipt QPC. The callback order and
        // full payload must survive, even when the inbox evicts an old item.
        let batch: Vec<_> = (0..QUEUE_LENGTH + 3).map(|i| Notice {
            event: if i == 4 { EVENT_OBJECT_FOCUS } else { EVENT_SYSTEM_FOREGROUND },
            window: WindowId(1 + i as u64), source_tick: Some(MessageTickMs(100)),
            receipt: QpcTick(120_000), ..EMPTY
        }).collect();
        for n in &batch { owner.pending.get_mut().push(*n); }
        owner.flush();
        let mut expected = batch.clone();
        for n in expected.iter_mut().filter(|n| n.event != EVENT_OBJECT_FOCUS) {
            n.timing = Some(screen_fix_protocol::ipc::elevated::WindowTiming {
                anchor: None, interval: Some((QpcTick(n.window.0 as i64), n.receipt)),
            });
        }
        let observed: Vec<_> = expected.iter().copied().filter(|n| n.event != EVENT_OBJECT_FOCUS).collect();
        assert_eq!(*seen.0.borrow(), observed);
        let delivered = inbox.drain().collect::<Vec<_>>();
        assert_eq!(delivered.as_slice(), &expected[3..]);
        assert!(inbox.drain().next().is_none());
        // Normal shutdown flushes the final accepted callback once.
        let tail = Notice { event: EVENT_SYSTEM_DESKTOPSWITCH, receipt: QpcTick(121_000), ..EMPTY };
        owner.pending.get_mut().push(tail);
        owner.finish();
        assert_eq!(inbox.drain().collect::<Vec<_>>(), vec![tail]);
        assert_eq!(seen.0.borrow().last(), Some(&tail));
        assert_eq!(seen.0.borrow().len(), observed.len() + 1);
        assert!(!inbox.running());
        eprintln!("PERF_LAST phase=winevent_fifo offered={} seen={} delivered={} evicted={}", batch.len(), observed.len(), delivered.len(), batch.len()-delivered.len());
    }

    #[test]
    fn native_overflow_records_each_original_receipt_before_reuse() {
        let mut ring = Pending::new();
        let dropped = RING_LENGTH * 2 + 3;
        for i in 1..=RING_LENGTH + dropped {
            ring.push(Notice { receipt: QpcTick(i as i64), ..EMPTY });
            if i == RING_LENGTH { assert_eq!(ring.overflow, None); }
            if i == RING_LENGTH + 1 { assert_eq!(ring.overflow, Some(LossSpan::at(QpcTick(1)))); }
        }
        let ring = UnsafeCell::new(ring);
        let send = ConcurrentQueue::bounded(RING_LENGTH);
        let loss = LossCounter::default();
        for _ in 0..2 { flush_pending(&ring, &send, &|span| loss.note(span), None); }
        assert_eq!(loss.take(), Some(LossSpan { first: QpcTick(1), last: QpcTick(dropped as i64), count: dropped as u64 }));
        for i in dropped + 1..=RING_LENGTH + dropped { assert_eq!(send.pop().unwrap().receipt, QpcTick(i as i64)); }
        assert!(send.is_empty());
    }

    #[test]
    fn callback_loss_with_missing_stamp_and_reentrant_notice_reaches_the_next_batch() {
        struct Reenter(Cell<u64>);
        impl ForegroundObserver for Reenter {
            fn notice(&self, _: &mut Notice) {}
            fn source_lost(&self, span: LossSpan) {
                let count = self.0.get();
                assert_eq!(span, LossSpan::at(QpcTick(if count == 0 { 0 } else { 17 })));
                self.0.set(count + span.count);
                if span.first == QpcTick(0) {
                    enqueue(EVENT_SYSTEM_FOREGROUND, 42_usize as HWND, 0, 7, None);
                }
            }
            fn closed(&self, _: ForegroundExit) {}
        }
        let observer = Arc::new(Reenter(Cell::new(0)));
        let (mut owner, inbox) = local_foreground(observer.clone());
        let ring = owner.pending.get_mut();
        ring.lost = Some(LossSpan::at(QpcTick(0)));
        ring.overflow = Some(LossSpan::at(QpcTick(17)));
        owner.flush();
        assert_eq!(inbox.take_loss(), Some(LossSpan { first: QpcTick(17), last: QpcTick(17), count: 2 }));
        assert!(inbox.drain().next().is_none());
        owner.finish();
        assert_eq!(observer.0.get(), 2);
        let notices = inbox.drain().collect::<Vec<_>>();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].window, WindowId(42));
        assert_eq!(inbox.take_loss(), None);
    }

    #[test]
    fn local_observer_updates_are_visible_to_the_next_buffer_step() {
        struct Local(std::rc::Rc<Cell<u32>>);
        impl ForegroundObserver for Local {
            fn notice(&self, _: &mut Notice) { self.0.set(self.0.get() + 1); }
            fn source_lost(&self, _: LossSpan) {}
            fn closed(&self, _: ForegroundExit) {}
        }
        let service: BufferService = Box::new(|| {
            let count = std::rc::Rc::new(Cell::new(0));
            let observer = Arc::new(Local(count.clone()));
            (observer, Box::new(move || {
                assert_eq!(count.get(), 1);
                None
            }))
        });
        let (observer, mut step) = service();
        let mut pending = Pending::new();
        pending.notices[0] = EMPTY;
        pending.used = 1;
        flush_pending(&UnsafeCell::new(pending), &ConcurrentQueue::bounded(1), &|_| panic!("unexpected loss"), Some(&observer));
        assert_eq!(step(), None);
    }

    #[test]
    fn location_loss_count_and_bounds_move_together_through_final_drain() {
        let early = LossSpan::at(QpcTick(10));
        let late = LossSpan::at(QpcTick(30));
        for drain_early in [false, true] {
            let (send, mut receive) = fifo::channel_with_capacity(Default::default(), 1);
            send.send(early);
            if drain_early { assert_eq!(receive.try_recv().unwrap(), early); }
            let mut final_batch = Pending::new();
            final_batch.lost = Some(late);
            flush_pending(&UnsafeCell::new(final_batch), &ConcurrentQueue::bounded(1),
                &|span| send.send(span), None);
            drop(send);
            // The one-slot FIFO holds the final batch whether or not the
            // consumer took the preceding one. Only flush_pending merges
            // the two sources within one batch.
            assert_eq!(receive.try_recv().unwrap(), late);
            assert!(receive.is_drained());
        }
        let (send, mut receive) = fifo::channel_with_capacity(Default::default(), 1);
        let mut final_batch = Pending::new();
        final_batch.lost = Some(LossSpan::at(QpcTick(0)));
        final_batch.overflow = Some(LossSpan { first: early.first, last: late.last, count: 2 });
        flush_pending(&UnsafeCell::new(final_batch), &ConcurrentQueue::bounded(1),
            &|span| send.send(span), None);
        drop(send);
        assert_eq!(receive.try_recv().unwrap(), LossSpan { first: early.first, last: late.last, count: 3 });
        assert!(receive.is_drained());
        let missing = LossSpan::at(QpcTick(0));
        for (mut new, old) in [(missing, early), (early, missing)] {
            merge_location_loss(&mut new, old);
            assert_eq!(new, LossSpan { count: 2, ..early });
        }
    }

    #[test]
    fn final_flush_delivers_loss_even_without_a_queued_notice() {
        let span = LossSpan { first: QpcTick(7), last: QpcTick(11), count: 2 };
        let mut pending = Pending::new();
        pending.lost = Some(span);
        let ring = UnsafeCell::new(pending);
        let send = ConcurrentQueue::bounded(1);
        let lost = LossCounter::default();
        flush_pending(&ring, &send, &|span| lost.note(span), None);
        flush_pending(&ring, &send, &|span| lost.note(span), None);
        assert!(send.is_empty());
        assert_eq!(lost.take(), Some(span));
    }

    #[test]
    fn queue_eviction_does_not_extend_native_source_loss() {
        #[derive(Default)]
        struct LossObserver { source: std::sync::Mutex<Vec<LossSpan>>, accepted: AtomicUsize }
        impl ForegroundObserver for LossObserver {
            fn notice(&self, _: &mut Notice) { self.accepted.fetch_add(1, Acquire); }
            fn source_lost(&self, span: LossSpan) { self.source.lock().unwrap().push(span); }
            fn closed(&self, _: ForegroundExit) {}
        }
        let observer = Arc::new(LossObserver::default());
        let delivery: Arc<dyn ForegroundObserver> = observer.clone();
        let send = ConcurrentQueue::bounded(1);
        send.push(Notice { receipt: QpcTick(5), ..EMPTY }).unwrap();
        let lost = LossCounter::default();
        let mut pending = Pending::new();
        pending.notices[0] = Notice { receipt: QpcTick(20), ..EMPTY };
        pending.used = 1;
        let original = LossSpan { first: QpcTick(10), last: QpcTick(15), count: 2 };
        pending.overflow = Some(original);
        flush_pending(&UnsafeCell::new(pending), &send, &|span| lost.note(span), Some(&delivery));
        assert_eq!(observer.source.lock().unwrap().as_slice(), &[original]);
        assert_eq!(observer.accepted.load(Acquire), 1);
        assert_eq!(lost.take(), Some(original));
        assert_eq!(send.pop().unwrap().receipt, QpcTick(20));
    }

    #[test]
    fn foreground_unexpected_return_is_not_a_successful_stop() {
        let observer = Arc::new(Observer::default());
        let (mut foreground, inbox) = local_foreground(observer.clone());
        let ring = foreground.pending.get_mut();
        ring.push(Notice { receipt: QpcTick(20), ..EMPTY });
        ring.overflow = Some(LossSpan::at(QpcTick(10)));
        assert!(inbox.running());
        // Dropping the active owner without servicing finish is an abnormal exit.
        drop(foreground);
        assert_eq!(observer.closed.get(), Some(ForegroundExit::Unexpected));
        assert!(!inbox.running());
        assert_eq!(inbox.take_loss(), Some(LossSpan::at(QpcTick(10))));
        let tail = inbox.drain().collect::<Vec<_>>();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].receipt, QpcTick(20));
        drop(inbox);
        assert_eq!(observer.closed.get(), Some(ForegroundExit::Unexpected));
    }

    #[test]
    fn panicking_final_observer_leaves_no_live_inbox() {
        struct Broken { at: &'static str, closed: Cell<Option<ForegroundExit>> }
        impl ForegroundObserver for Broken {
            fn notice(&self, _: &mut Notice) { assert_ne!(self.at, "notice"); }
            fn source_lost(&self, _: LossSpan) { assert_ne!(self.at, "loss"); }
            fn closed(&self, exit: ForegroundExit) {
                assert_eq!(self.closed.replace(Some(exit)), None);
                assert_ne!(self.at, "close");
            }
        }
        for at in ["notice", "loss", "close"] {
            let observer = Arc::new(Broken { at, closed: Cell::new(None) });
            let (mut foreground, inbox) = local_foreground(observer.clone());
            let ring = foreground.pending.get_mut();
            ring.push(EMPTY);
            ring.overflow = Some(LossSpan::at(QpcTick(10)));
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| foreground.finish())).is_err());
            assert!(!inbox.running());
            let expected = if at == "close" { ForegroundExit::Stopped } else { ForegroundExit::Unexpected };
            assert_eq!(observer.closed.get(), Some(expected));
            assert!(ACTIVE.with(|active| active.get().is_null()));
        }
    }

    #[test]
    fn foreground_accepted_receipts_survive_context_and_owner_closure() {
        let lost = Arc::new(LossCounter::default());
        let receive = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let send = Arc::clone(&receive);
        let inbox = ForegroundInbox(Arc::new(ForegroundReceipts {
            notices: receive, lost: lost.clone(), alive: AtomicBool::new(true),
        }), Default::default());
        let observer = Arc::new(Observer::default());
        let observed: Arc<dyn ForegroundObserver> = Arc::new(ObservedForeground {
            observer: observer.clone(), receipts: inbox.0.clone(),
        });
        let mut pending = Pending::new();
        pending.notices[0] = Notice { window: WindowId(1), receipt: QpcTick(10), ..EMPTY };
        pending.notices[1] = Notice { window: WindowId(2), receipt: QpcTick(20), ..EMPTY };
        pending.used = 2;
        pending.lost = Some(LossSpan::at(QpcTick(15)));
        flush_pending(&UnsafeCell::new(pending), &send, &|span| lost.note(span), Some(&observed));
        observed.closed(ForegroundExit::Stopped);
        drop(send);
        assert!(!inbox.running());
        assert_eq!(inbox.drain().map(|n| n.window.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(inbox.take_loss(), Some(LossSpan::at(QpcTick(15))));
        assert!(inbox.drain().next().is_none());
        assert_eq!(inbox.take_loss(), None);
        assert_eq!(observer.closed.get(), Some(ForegroundExit::Stopped));
    }

    #[test]
    #[ignore = "manual Windows buffer subscription/idle-stop probe"]
    fn buffer_context_stop_wakes_the_location_loop() {
        let observer = Arc::new(Observer::default());
        let (foreground, _inbox) = BufferForeground::open(observer).unwrap();
        let context = BufferContext::open().unwrap();
        let stop = context.stop.clone();
        use std::os::windows::io::{AsHandle, AsRawHandle};
        // Keep the thread handle to check termination after the actual Drop path.
        let thread = context.locations.as_handle().try_clone_to_owned().unwrap();
        drop(context);
        assert!(stop.load(Acquire));
        assert_eq!(unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(
            thread.as_raw_handle(), 2000) }, windows_sys::Win32::Foundation::WAIT_OBJECT_0);
        // The ordinary Pump requests stop before dropping Context. Keep its
        // receiver alive for the pending callback loss after the loop exits.
        let mut context = BufferContext::open().unwrap();
        let loss = LossSpan::at(QpcTick(17));
        // This thread owns the ring. Do not retain the borrow across Stop.
        context.pending.0.get_mut().overflow = Some(loss);
        context.request_stop();
        context.request_stop();
        assert_eq!(unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(
            context.locations.as_handle().as_raw_handle(), 2000) }, windows_sys::Win32::Foundation::WAIT_OBJECT_0);
        assert!(!context.running());
        let final_loss = context.take_loss().unwrap();
        assert!(final_loss.first <= loss.first && final_loss.last >= loss.last);
        assert_eq!(context.take_loss(), None);
        drop(context);
        foreground.finish();
    }

    #[test]
    #[ignore = "manual Windows event-owner subscription/idle-stop probe"]
    fn event_foreground_owner_stops_without_a_periodic_wake() {
        let observer = Arc::new(Observer::default());
        let (foreground, inbox) = BufferForeground::open(observer.clone()).expect("foreground subscription");
        assert!(inbox.running());
        // Context/enrichment may end while the foreground owner stays alive.
        let mut enrichment = BufferContext::open().expect("context enrichment");
        enrichment.request_stop();
        use std::os::windows::io::{AsHandle, AsRawHandle};
        assert_eq!(unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(
            enrichment.locations.as_handle().as_raw_handle(), 2000) }, windows_sys::Win32::Foundation::WAIT_OBJECT_0);
        drop(enrichment);
        assert!(inbox.running());
        foreground.finish();
        inbox.drain().for_each(drop);
        assert_eq!(observer.closed.get(), Some(ForegroundExit::Stopped));
        assert!(!inbox.running());
    }
}

#[cfg(test)]
#[path = "winevent_direct_tests.rs"]
mod direct_tests;
