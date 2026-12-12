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
/// waits. Only a separate event thread requires a transferable observer.
pub trait ForegroundObserver {
    fn notice(&self, notice: Notice);
    /// Native observation failure before delivery. FIFO eviction is accounted in Context.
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
    source_tick: None, receipt: QpcTick(0),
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
}

thread_local! {
    static BUFFER_DISPLAY: RefCell<Option<DisplayNotices>> = const { RefCell::new(None) };
    static MAIN_PROCESS_DISPLAY: Cell<bool> = const { Cell::new(false) };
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

/// Enrichment subscriptions retain their existing progress contract. The
/// independent foreground subscription is owned by the recording finalizer.
pub struct Notifications {
    stop: Arc<AtomicBool>,
    lost: Arc<LossCounter>,
    main: Option<JoinHandle<()>>,
    locations: Option<JoinHandle<()>>,
    threads: [u32; 2],
    progress: Arc<[AtomicI64; 2]>,
    notices: Arc<ConcurrentQueue<Notice>>,
}

impl Notifications {
    pub fn start() -> Result<Self, StartError> { Self::open(false, false) }
    pub fn start_scoped() -> Result<Self, StartError> { Self::open(true, false) }

    /// Use only with a separately owned ForegroundNotifications subscription.
    pub fn start_enrichment() -> Result<Self, StartError> { Self::open(false, true) }

    fn open(scoped: bool, split_foreground: bool) -> Result<Self, StartError> {
        let notices = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let send = Arc::clone(&notices);
        let stop = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(LossCounter::default());
        let progress = Arc::new([const { AtomicI64::new(0) }; 2]);
        let main_loss = lost.clone();
        let location_loss = lost.clone();
        let (main, main_thread) = start(Loop::Main, Arc::clone(&stop), move |span| main_loss.note(span),
            LoopWait::Progress(progress.clone()), send.clone(), scoped, split_foreground, None)?;
        let (locations, locations_thread) = match start(Loop::Locations, Arc::clone(&stop), move |span| location_loss.note(span),
            LoopWait::Progress(progress.clone()), send, scoped, split_foreground, None) {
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

    pub fn drain(&self) -> impl Iterator<Item = Notice> + use<> {
        let batch: [Option<Notice>; QUEUE_LENGTH] = std::array::from_fn(|_| self.notices.pop().ok());
        batch.into_iter().flatten()
    }

    /// Lost notices since the last drain.
    pub fn take_loss(&self) -> Option<LossSpan> {
        self.lost.take()
    }

    pub fn running(&self) -> bool {
        self.main.as_ref().is_some_and(|owner| !owner.is_finished())
            && self.locations.as_ref().is_some_and(|owner| !owner.is_finished())
    }

    /// Progress of the existing enrichment loops only. The optional event-only
    /// foreground owner does not certify time by waking periodically.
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
        let (locations, _) = start(Loop::Locations, stop.clone(), move |span| location_loss.send_merged(span, merge_location_loss),
            LoopWait::Messages(stop_wake.clone()), notices.clone(), false, true, None)?;
        Ok(Self { hooks: Some(hooks), pending, notices, lost: LossCounter::default(), location_losses, stop, locations, stop_wake })
    }

    pub fn drain(&self) -> impl Iterator<Item = Notice> + use<> {
        flush_pending(&self.pending.0, &self.notices, &|span| self.lost.note(span), None);
        let batch: [Option<Notice>; QUEUE_LENGTH] = std::array::from_fn(|_| self.notices.pop().ok());
        batch.into_iter().flatten()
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
    orderly_exit: AtomicBool,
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
        let notice = Notice { event: DISPLAY_CHANGE, window, object: 0, thread: 0, source_tick: None, receipt };
        match self.notices.force_push(notice) {
            Ok(Some(old)) => self.lost.note(LossSpan::at(old.receipt)),
            Err(_) => self.lost.note(LossSpan::at(receipt)),
            Ok(None) => {}
        }
    }
}

impl ForegroundInbox {
    pub fn drain(&self) -> Vec<Notice> {
        std::iter::from_fn(|| self.0.notices.pop().ok()).take(QUEUE_LENGTH).collect()
    }
    pub fn take_loss(&self) -> Option<LossSpan> {
        self.0.lost.take()
    }
    pub fn running(&self) -> bool { self.0.alive.load(Acquire) }
}

pub struct ForegroundNotifications {
    stop: Arc<AtomicBool>,
    stop_wake: Arc<WakeEvent>,
    owner: Option<JoinHandle<()>>,
    thread: u32,
    receipts: Arc<ForegroundReceipts>,
    inbox: Option<ForegroundInbox>,
}

struct ObservedForeground<T: ?Sized> {
    observer: Arc<T>,
    receipts: Arc<ForegroundReceipts>,
}
impl<T: ForegroundObserver + ?Sized> ForegroundObserver for ObservedForeground<T> {
    fn notice(&self, notice: Notice) {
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
        self.receipts.orderly_exit.store(exit == ForegroundExit::Stopped, Release);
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
            notices: send.clone(), lost: lost.clone(), alive: AtomicBool::new(true), orderly_exit: AtomicBool::new(false),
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
        self.flush();
        self.observer.closed(if self.orderly { ForegroundExit::Stopped } else { ForegroundExit::Unexpected });
    }
}

impl ForegroundNotifications {
    pub fn start(observer: Arc<dyn ForegroundObserver + Send + Sync>) -> Result<Self, StartError> {
        let wake = Arc::new(WakeEvent::new(false).map_err(StartError::Spawn)?);
        let stop_wake = wake;
        let stop = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(LossCounter::default());
        let notices = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let send = Arc::clone(&notices);
        let inbox = ForegroundInbox(Arc::new(ForegroundReceipts {
            notices, lost: lost.clone(), alive: AtomicBool::new(true), orderly_exit: AtomicBool::new(false),
        }), Default::default());
        let observer = Arc::new(ObservedForeground { observer, receipts: inbox.0.clone() });
        let (owner, thread) = start(Loop::Foreground, stop.clone(), move |span| lost.note(span), LoopWait::Messages(stop_wake.clone()), send,
            false, true, Some(observer))?;
        Ok(Self { stop, stop_wake, owner: Some(owner), thread, receipts: inbox.0.clone(), inbox: Some(inbox) })
    }
    pub fn take_inbox(&mut self) -> Option<ForegroundInbox> { self.inbox.take() }
    fn request_stop(&self) {
        self.stop.store(true, Release);
        let _ = self.stop_wake.set();
        wake(self.thread);
    }
    /// Unsubscribe, finish accepted callbacks, then allow the final receipt drain.
    /// This is not a barrier proving that Windows delivered every physical change.
    pub fn stop_producer(&mut self) -> bool {
        self.request_stop();
        let joined = self.owner.take().is_none_or(|owner| owner.join().is_ok());
        joined && self.receipts.orderly_exit.load(Acquire)
    }
}
impl Drop for ForegroundNotifications {
    fn drop(&mut self) { self.request_stop(); }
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
    if let Some(span) = pending.lost {
        lost(span);
        if let Some(observer) = observer { observer.source_lost(span); }
    }
    if let Some(span) = pending.overflow { lost(span); }
    let (wrapped, tail) = pending.notices[..pending.used].split_at(pending.head);
    for notice in tail.iter().chain(wrapped) {
        if let Some(observer) = observer { observer.notice(*notice); }
        let discarded = match send.force_push(*notice) {
            Ok(displaced) => displaced,
            Err(_) => Some(*notice),
        };
        if let Some(discarded) = discarded {
            lost(LossSpan::at(discarded.receipt));
        }
    }
}

enum LoopWait {
    Progress(Arc<[AtomicI64; 2]>),
    Messages(Arc<WakeEvent>),
}

/// Start a loop thread; returns its owner and its thread ID.
fn start(
    kind: Loop, stop: Arc<AtomicBool>, lost: impl Fn(LossSpan) + Send + 'static, wait: LoopWait, send: Arc<ConcurrentQueue<Notice>>,
    scoped: bool, split_foreground: bool, observer: Option<Arc<dyn ForegroundObserver + Send + Sync>>,
) -> Result<(JoinHandle<()>, u32), StartError> {
    let name = match kind { Loop::Main => "context-window", Loop::Locations => "context-location", Loop::Foreground => "foreground-events" };
    let worker_stop = Arc::clone(&stop);
    // A loop that has not reported ready observes the stop flag before its first wait.
    let failure_wake = match &wait { LoopWait::Messages(wake) => Some(wake.clone()), LoopWait::Progress(_) => None };
    let on_failure = || {
        stop.store(true, Release);
        if let Some(wake) = &failure_wake { let _ = wake.set(); }
    };
    let started = owner::spawn(name, scoped, on_failure, move |ready| {
        let observer: Option<Arc<dyn ForegroundObserver>> = observer.map(|value| value as Arc<dyn ForegroundObserver>);
        struct ObserverClosed { observer: Option<Arc<dyn ForegroundObserver>>, exit: ForegroundExit }
        impl Drop for ObserverClosed {
            fn drop(&mut self) { if let Some(observer) = &self.observer { observer.closed(self.exit); } }
        }
        let mut observer_closed = ObserverClosed { observer: observer.clone(), exit: ForegroundExit::Unexpected };
        let storage = UnsafeCell::new(Pending::new());
        let _binding = Binding::install(&storage);
        struct FinalDrain<'a> {
            storage: &'a UnsafeCell<Pending>, send: &'a ConcurrentQueue<Notice>, lost: &'a dyn Fn(LossSpan),
            observer: Option<&'a Arc<dyn ForegroundObserver>>,
        }
        impl Drop for FinalDrain<'_> {
            fn drop(&mut self) { flush_pending(self.storage, self.send, self.lost, self.observer); }
        }
        // Declared before hooks: unsubscribe first, then drain accepted callbacks,
        // then clear TLS. This also covers WM_QUIT and failed waits.
        let _final_drain = FinalDrain { storage: &storage, send: &send, lost: &lost, observer: observer.as_ref() };
        MAIN_PROCESS_DISPLAY.with(|flag| flag.set(split_foreground));
        let hooks = Hooks::open(kind, split_foreground, false);
        let window = match kind {
            Loop::Main => HiddenWindow::open().map(Some),
            Loop::Locations | Loop::Foreground => Ok(None),
        };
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
            flush_pending(&storage, &send, &lost, observer.as_ref());
            if exhausted && let LoopWait::Progress(progress) = &wait {
                match kind {
                    Loop::Main => progress[0].store(before, Release),
                    Loop::Locations => progress[1].store(before, Release),
                    Loop::Foreground => {},
                }
            }
            if !busy {
                // Wait for new messages, a stop wake or the next progress update.
                if let LoopWait::Messages(wake) = &wait {
                    if wake.wait_messages(u32::MAX).is_err() { return; }
                } else if unsafe { MsgWaitForMultipleObjectsEx(0, null(), IDLE_WAIT_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
                    == windows_sys::Win32::Foundation::WAIT_FAILED { return; }
            }
        }
        observer_closed.exit = ForegroundExit::Stopped;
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
        let slot = if pending.used == RING_LENGTH {
            let oldest = pending.head;
            let receipt = pending.notices[oldest].receipt;
            match &mut pending.overflow {
                Some(span) => span.note(receipt),
                None => pending.overflow = Some(LossSpan::at(receipt)),
            }
            pending.head = (oldest + 1) % RING_LENGTH;
            oldest
        } else {
            pending.used += 1;
            pending.used - 1
        };
        pending.notices[slot] = Notice {
            event, window: WindowId(window as usize as u64), object, thread, source_tick, receipt: QpcTick(qpc),
        };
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
        WM_DISPLAYCHANGE if !MAIN_PROCESS_DISPLAY.with(Cell::get) => DISPLAY_CHANGE,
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

    struct Observer { closed: AtomicUsize }
    impl ForegroundObserver for Observer {
        fn notice(&self, _: Notice) {}
        fn source_lost(&self, _: LossSpan) {}
        fn closed(&self, _: ForegroundExit) { self.closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
    }

    #[test]
    fn local_observer_updates_are_visible_to_the_next_buffer_step() {
        struct Local(std::rc::Rc<Cell<u32>>);
        impl ForegroundObserver for Local {
            fn notice(&self, _: Notice) { self.0.set(self.0.get() + 1); }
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
            send.send_merged(early, merge_location_loss);
            if drain_early { assert_eq!(receive.try_recv().unwrap(), early); }
            let mut final_batch = Pending::new();
            final_batch.lost = Some(late);
            flush_pending(&UnsafeCell::new(final_batch), &ConcurrentQueue::bounded(1),
                &|span| send.send_merged(span, merge_location_loss), None);
            drop(send);
            let expected = if drain_early { late } else { LossSpan { first: early.first, last: late.last, count: 2 } };
            assert_eq!(receive.try_recv().unwrap(), expected);
            assert!(receive.is_drained());
        }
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
    fn queue_overflow_is_counted_without_notifying_the_foreground_observer() {
        #[derive(Default)]
        struct LossObserver { source: std::sync::Mutex<Vec<LossSpan>>, accepted: AtomicUsize }
        impl ForegroundObserver for LossObserver {
            fn notice(&self, _: Notice) { self.accepted.fetch_add(1, Acquire); }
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
        assert!(observer.source.lock().unwrap().is_empty());
        assert_eq!(observer.accepted.load(Acquire), 1);
        assert_eq!(lost.take(), Some(LossSpan { first: QpcTick(5), last: original.last, count: 3 }));
        assert_eq!(send.pop().unwrap().receipt, QpcTick(20));
    }

    #[test]
    fn foreground_unexpected_return_is_not_a_successful_stop() {
        for stopped_before_callback in [false, true] {
            let stop = Arc::new(AtomicBool::new(stopped_before_callback));
            let lost = Arc::new(LossCounter::default());
            let receive = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
            let send = Arc::clone(&receive);
            let inbox = ForegroundInbox(Arc::new(ForegroundReceipts {
                notices: receive, lost, alive: AtomicBool::new(true),
                orderly_exit: AtomicBool::new(false),
            }), Default::default());
            let observer = Arc::new(Observer { closed: AtomicUsize::new(0) });
            let observed = ObservedForeground { observer: observer.clone(), receipts: inbox.0.clone() };
            let (ready, entered) = std::sync::mpsc::sync_channel(1);
            let owner = std::thread::spawn(move || {
                // The native path already selected an error return. A racing
                // Stop must not rewrite its cause merely because its flag is set.
                observed.closed(ForegroundExit::Unexpected);
                ready.send(()).unwrap();
                drop(send);
            });
            entered.recv().unwrap();
            let mut notifications = ForegroundNotifications {
                stop, stop_wake: Arc::new(WakeEvent::new(false).unwrap()),
                owner: Some(owner), thread: 0, receipts: inbox.0.clone(), inbox: Some(inbox),
            };
            assert!(!notifications.stop_producer());
            assert!(!notifications.stop_producer(), "the failed outcome is sticky");
            assert!(!notifications.take_inbox().unwrap().running());
            assert_eq!(observer.closed.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn foreground_accepted_receipts_survive_context_and_owner_closure() {
        let lost = Arc::new(LossCounter::default());
        let receive = Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let send = Arc::clone(&receive);
        let inbox = ForegroundInbox(Arc::new(ForegroundReceipts {
            notices: receive, lost: lost.clone(), alive: AtomicBool::new(true),
            orderly_exit: AtomicBool::new(false),
        }), Default::default());
        let observer = Arc::new(Observer { closed: AtomicUsize::new(0) });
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
        assert_eq!(inbox.drain().iter().map(|n| n.window.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(inbox.take_loss(), Some(LossSpan::at(QpcTick(15))));
        assert!(inbox.drain().is_empty());
        assert_eq!(inbox.take_loss(), None);
        assert_eq!(observer.closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    #[ignore = "manual Windows buffer subscription/idle-stop probe"]
    fn buffer_context_stop_wakes_the_location_loop() {
        let observer = Arc::new(Observer { closed: AtomicUsize::new(0) });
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
        let observer = Arc::new(Observer { closed: AtomicUsize::new(0) });
        let mut notifications = ForegroundNotifications::start(observer.clone()).expect("foreground subscription");
        let inbox = notifications.take_inbox().unwrap();
        assert!(inbox.running());
        // Context/enrichment may end while the foreground owner stays alive.
        let enrichment = Notifications::start_enrichment().expect("context enrichment");
        assert!(enrichment.join());
        assert!(notifications.take_inbox().is_none());
        assert!(inbox.running());
        assert!(notifications.stop_producer());
        let _accepted_tail = inbox.drain();
        assert_eq!(observer.closed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!inbox.running());
    }
}
