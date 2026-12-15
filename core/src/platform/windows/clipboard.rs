//! Opt-in clipboard notifications and delayed-rendering reads belong to this
//! owner alone. The context gate must approve one concrete change before a read.

use std::{
    mem::align_of,
    ops::ControlFlow::{self, Break, Continue},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HGLOBAL, HINSTANCE, HWND},
        System::{
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, GetClipboardData, GetClipboardOwner,
                GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
                RegisterClipboardFormatW, RemoveClipboardFormatListener,
            },
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::CF_UNICODETEXT,
        },
        UI::WindowsAndMessaging::*,
    },
    core::w,
};
use windows_sys::Win32::System::Threading::INFINITE;

use screen_fix_native_observation::{owner::{self, StartupError}, wake::WakeEvent};

use crate::{protocol::{MessageTickMs, QpcTick, ipc::elevated::VisitBinding}, platform::windows::controller::ActiveSourceProof};

use super::{
    ProbeError, clock, context::{FocusGuard, Invalidation, Visit, identity::WindowProcess},
    io_error, pipeline::channel, stage, unavailable,
};

const MAX_BYTES: usize = 64 * 1024;
pub(super) const MAX_AGE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Notice {
    pub sequence: u32,
    pub source_tick: MessageTickMs,
    pub received: QpcTick,
    pub foreground: WindowProcess,
    pub owner: Option<WindowProcess>,
    pub observed: Instant,
}

struct Grant {
    notice: Notice,
    visit: Visit,
    focus: Authorization,
}

enum Authorization {
    Ordinary(FocusGuard),
    Elevated { until: QpcTick, source: ActiveSourceProof },
}

enum ClipboardCommand {
    Read(Grant),
    Invalidate { visit: VisitBinding, change: Option<Invalidation> },
}

pub(super) struct Read {
    pub notice: Notice,
    pub visit: Visit,
    pub started: QpcTick,
    pub completed: QpcTick,
    /// None when the text exceeds the 64 KiB bound (`too_large`, C3).
    pub text: Option<String>,
}

pub(super) struct Worker {
    thread: thread::JoinHandle<()>,
    notices: channel::Receiver<Notice>,
    grants: channel::Sender<ClipboardCommand>,
    results: channel::Receiver<Read>,
}

impl Worker {
    pub fn start() -> Result<Self, ProbeError> {
        let (notice, notices) = channel::channel(Default::default());
        let (result, results) = channel::channel(Default::default());
        let wake = Arc::new(WakeEvent::new(false)
            .map_err(|error| io_error("Create the clipboard owner wake", error))?);
        let (grants, mut approved) = channel::channel::<ClipboardCommand>(Arc::new(channel::Wake::for_messages(wake.clone())));
        let owner_wake = wake;
        let started = owner::spawn("context-clipboard", false, || {}, move |ready| {
            let owner = match ClipboardWindow::open() {
                Ok(owner) => owner,
                Err(error) => {
                    ready.fail(error);
                    return;
                }
            };
            if !ready.ready(()) {
                return;
            }
            let mut last_sequence = unsafe { GetClipboardSequenceNumber() };
            while !approved.is_closed() {
                let mut message = MSG::default();
                for _ in 0..64 {
                    if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                        break;
                    }
                    if message.message == WM_QUIT {
                        return;
                    }
                    if message.message == WM_CLIPBOARDUPDATE && message.hwnd == owner.0 {
                        let sequence = unsafe { GetClipboardSequenceNumber() };
                        if sequence != 0 && sequence != last_sequence {
                            last_sequence = sequence;
                            if let Some(observation) = observe(sequence, MessageTickMs(message.time))
                            { notice.send(observation); }
                        }
                    } else {
                        unsafe { DispatchMessageW(&message) };
                    }
                }
                if let Ok(mut command) = approved.try_recv() {
                    while let ClipboardCommand::Read(grant) = command {
                        if approved.is_closed() { return; }
                        match owner.read(grant, &mut approved) {
                            Break(Some(next)) => command = next,
                            Break(None) => break,
                            Continue(read) => {
                                result.send(read);
                                break;
                            }
                        }
                    }
                    continue;
                }
                // Wake on a clipboard or other message, a grant, or stop.
                if owner_wake.wait_messages(INFINITE).is_err() {
                    return;
                }
            }
        });
        let thread = match started {
            Ok((owner, ())) => owner.handle,
            Err(StartupError::Spawn(error)) => return Err(io_error("Start the opt-in clipboard owner", error)),
            Err(StartupError::Failed(error)) => return Err(error),
            Err(StartupError::Timeout) => return Err(unavailable("The clipboard owner did not start")),
        };
        Ok(Self { thread, notices, grants, results })
    }

    /// The owner thread ended without being stopped (§6.2 row 17).
    pub fn exited(&self) -> bool { self.thread.is_finished() }

    pub fn notices(&mut self) -> impl Iterator<Item = Notice> + '_ {
        std::iter::from_fn(|| self.notices.try_recv().ok()).take(channel::CAPACITY)
    }

    /// Returns false when the grant owner is gone.
    pub fn grant(&self, notice: Notice, visit: Visit, focus: FocusGuard) -> bool {
        self.submit(Grant { notice, visit, focus: Authorization::Ordinary(focus) })
    }

    pub fn grant_elevated(&self, notice: Notice, visit: Visit, until: QpcTick, source: ActiveSourceProof) -> bool {
        self.submit(Grant { notice, visit, focus: Authorization::Elevated { until, source } })
    }

    pub fn invalidate(&self, visit: VisitBinding, change: Option<Invalidation>) {
        self.grants.send(ClipboardCommand::Invalidate { visit, change });
    }

    fn submit(&self, grant: Grant) -> bool {
        self.grants.send_or_return(ClipboardCommand::Read(grant), |_| ()).is_ok()
    }

    pub fn results(&mut self) -> impl Iterator<Item = Read> + '_ {
        std::iter::from_fn(|| self.results.try_recv().ok()).take(channel::CAPACITY)
    }
}

fn observe(sequence: u32, source_tick: MessageTickMs) -> Option<Notice> {
    let received = clock::qpc().ok()?;
    let foreground = WindowProcess::foreground()?;
    let owner = clipboard_owner()?;
    if owner.is_some_and(|owner| owner.process != foreground.process)
        || unsafe { GetClipboardSequenceNumber() } != sequence
        || WindowProcess::foreground() != Some(foreground)
    {
        return None;
    }
    Some(Notice { sequence, source_tick, received, foreground, owner, observed: Instant::now() })
}

fn clipboard_owner() -> Option<Option<WindowProcess>> {
    match unsafe { GetClipboardOwner() } {
        Ok(window) if !window.0.is_null() => WindowProcess::read(window).map(Some),
        _ => Some(None),
    }
}

struct ClipboardWindow(HWND, ExclusionFormats);

struct ExclusionFormats {
    monitor: u32,
    history: u32,
}

impl ClipboardWindow {
    fn open() -> Result<Self, ProbeError> {
        let monitor = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
        let history = unsafe { RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")) };
        if monitor == 0 || history == 0 {
            return Err(unavailable("Could not register clipboard exclusion formats"));
        }
        let window = stage(unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("screen_fix clipboard"), WINDOW_STYLE(0),
                0, 0, 0, 0, Some(HWND_MESSAGE), None, None::<HINSTANCE>, None)
        }, "Create the clipboard listener window")?;
        let worker = Self(window, ExclusionFormats { monitor, history });
        stage(unsafe { AddClipboardFormatListener(window) }, "Subscribe to opt-in clipboard changes")?;
        Ok(worker)
    }

    fn read(&self, grant: Grant, commands: &mut channel::Receiver<ClipboardCommand>)
        -> ControlFlow<Option<ClipboardCommand>, Read>
    {
        let mut check = || {
            if !valid(&grant) { return Break(None); }
            interrupted(grant.visit.elevated_binding(), commands)
        };
        let Ok(started) = clock::qpc() else { return Break(None); };
        check()?;
        if unsafe { OpenClipboard(Some(self.0)) }.is_err() { return Break(None); }
        let clipboard = OpenedClipboard;
        check()?;
        self.exclude_formats(&mut check)?;
        let format = CF_UNICODETEXT.0 as u32;
        if unsafe { IsClipboardFormatAvailable(format) }.is_err() { return Break(None); }
        check()?;
        let Ok(handle) = (unsafe { GetClipboardData(format) }) else { return Break(None); };
        // Delayed rendering may have outlived this visit. Check before copying.
        check()?;
        let memory = HGLOBAL(handle.0);
        // Text over the bound is recorded as a change without content.
        let Some(text) = read_global(memory, MAX_BYTES, Some(None), clipboard_text) else {
            return Break(None);
        };
        drop(clipboard);
        check()?;
        let Ok(completed) = clock::qpc() else { return Break(None); };
        Continue(Read { notice: grant.notice, visit: grant.visit, started, completed, text })
    }

    fn exclude_formats(&self, check: &mut impl FnMut() -> ControlFlow<Option<ClipboardCommand>>)
        -> ControlFlow<Option<ClipboardCommand>>
    {
        if unsafe { IsClipboardFormatAvailable(self.1.monitor) }.is_ok() { return Break(None); }
        if unsafe { IsClipboardFormatAvailable(self.1.history) }.is_err() { return Continue(()); }
        check()?;
        let Ok(handle) = (unsafe { GetClipboardData(self.1.history) }) else { return Break(None); };
        check()?;
        if read_global(HGLOBAL(handle.0), 64, None, |data| {
            Some(u32::from_le_bytes(data.get(..4)?.try_into().ok()?) == 0)
        }).unwrap_or(true) { Break(None) } else { Continue(()) }
    }
}

/// A subsequent Read supersedes only an elevated operation. Return the command
/// directly to the worker so the current clipboard closes before the next open.
fn interrupted(current: Option<VisitBinding>, commands: &mut channel::Receiver<ClipboardCommand>)
    -> ControlFlow<Option<ClipboardCommand>>
{
    if let Some(current) = current {
        while let Ok(command) = commands.try_recv() {
            match command {
                ClipboardCommand::Invalidate { visit, change } => {
                    if visit == current {
                        return Break(Some(ClipboardCommand::Invalidate { visit, change }));
                    }
                }
                read @ ClipboardCommand::Read(_) => return Break(Some(read)),
            }
        }
    }
    // A close may have ended the drain after another visit's withdrawal.
    if commands.is_closed() { Break(None) } else { Continue(()) }
}

impl Drop for ClipboardWindow {
    fn drop(&mut self) {
        let _ = unsafe { RemoveClipboardFormatListener(self.0) };
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

struct OpenedClipboard;

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

struct LockedMemory(HGLOBAL);

impl Drop for LockedMemory {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.0) };
    }
}

// Outer None rejects a malformed read. Inner None keeps only the change.
fn clipboard_text(data: &[u8]) -> Option<Option<String>> {
    if data.len() < 2 || data.len() % 2 != 0 || (data.as_ptr() as usize) % align_of::<u16>() != 0 {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u16>(), data.len() / 2) };
    decode_text(units)
}

fn decode_text(units: &[u16]) -> Option<Option<String>> {
    let end = units.iter().position(|unit| *unit == 0)?;
    let text = String::from_utf16(&units[..end]).ok()?;
    if text.is_empty() { return None; }
    Some((text.len() <= MAX_BYTES).then_some(text))
}

fn read_global<T>(memory: HGLOBAL, max: usize, oversized: Option<T>, read: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    let bytes = unsafe { GlobalSize(memory) };
    if bytes == 0 { return None; }
    if bytes > max { return oversized; }
    let pointer = unsafe { GlobalLock(memory) }.cast::<u8>();
    if pointer.is_null() {
        return None;
    }
    let _lock = LockedMemory(memory);
    // Clipboard keeps the owned HGLOBAL live; the lock pins the buffer.
    read(unsafe { std::slice::from_raw_parts(pointer, bytes) })
}

pub(super) fn notice_current(notice: Notice, visit: Visit) -> bool {
    notice.observed.elapsed() < MAX_AGE
        && unsafe { GetClipboardSequenceNumber() } == notice.sequence
        && clipboard_owner() == Some(notice.owner)
        && WindowProcess::foreground() == Some(visit.foreground)
        && visit.foreground == notice.foreground
}

fn valid(grant: &Grant) -> bool {
    let authorized = match &grant.focus {
        Authorization::Ordinary(focus) => focus.current() && grant.visit.clipboard_focus_is_current(),
        Authorization::Elevated { until, source } => source.current()
            && clock::qpc().is_ok_and(|now| now < *until)
            && grant.visit.elevated_clipboard_focus_is_current(),
    };
    authorized && notice_current(grant.notice, grant.visit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::context::tests::visit;
    use crate::protocol::{AdmissionEpoch, FocusGeneration};
    use std::num::NonZeroU64;

    #[test]
    fn clipboard_text_distinguishes_invalid_data_from_a_change_without_content() {
        assert_eq!(decode_text(&[65, 0]), Some(Some(String::from("A"))));
        assert_eq!(decode_text(&[65]), None);
        assert_eq!(decode_text(&[0]), None);
        assert_eq!(decode_text(&[0xD800, 0]), None);
        let mut units = vec![0x0800; MAX_BYTES / 3 + 1];
        units.push(0);
        assert_eq!(decode_text(&units), Some(None));
    }

    fn binding(revision: u64) -> VisitBinding {
        VisitBinding {
            epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN,
            witness_revision: 1, foreground: visit(1, 42, 7, 0).foreground.into(),
            focus_generation: FocusGeneration(revision), focus_revision: revision, resync_revision: NonZeroU64::MIN,
        }
    }

    fn ordinary(sequence: u32) -> ClipboardCommand {
        let visit = visit(3, 42, 7, 0);
        let notice = Notice { sequence, source_tick: MessageTickMs(0), received: QpcTick(1),
            foreground: visit.foreground, owner: None, observed: Instant::now() };
        ClipboardCommand::Read(Grant { notice, visit, focus: Authorization::Ordinary(FocusGuard::fixture(visit.generation)) })
    }

    #[test]
    fn original_focus_cut_survives_return_to_same_window() {
        let (send, mut commands) = channel::channel(Default::default());
        let old = binding(1);
        let resumed = binding(3);
        assert_eq!(old.foreground, resumed.foreground);
        let cut = || ClipboardCommand::Invalidate { visit: old, change: Some(Invalidation::Focus(QpcTick(12))) };
        send.send(cut());
        assert!(matches!(interrupted(Some(old), &mut commands),
            Break(Some(ClipboardCommand::Invalidate { visit, change: Some(Invalidation::Focus(QpcTick(12))) })) if visit == old));
        send.send(cut());
        assert!(interrupted(Some(resumed), &mut commands).is_continue());
        assert!(commands.is_empty());
    }

    #[test]
    fn withdrawal_during_rendering_and_close_after_extraction() {
        let (send, mut commands) = channel::channel(Default::default());
        let visit = binding(1);
        for change in [Some(Invalidation::Foreground(QpcTick(13))), None] {
            assert!(interrupted(Some(visit), &mut commands).is_continue());
            send.send(ClipboardCommand::Invalidate { visit, change });
            assert!(interrupted(Some(visit), &mut commands).is_break());
        }
        send.send(ordinary(2));
        assert!(matches!(interrupted(Some(visit), &mut commands), Break(Some(ClipboardCommand::Read(_)))));
        send.send(ClipboardCommand::Invalidate { visit: binding(2), change: None });
        drop(send);
        assert!(matches!(interrupted(None, &mut commands), Break(None)));
        assert!(matches!(interrupted(Some(visit), &mut commands), Break(None)));
    }

    #[test]
    fn next_read_supersedes_even_after_eviction_and_ordinary_work_stays_fifo() {
        let (send, mut commands) = channel::channel_with_capacity(Default::default(), 2);
        let visit = binding(1);
        send.send(ClipboardCommand::Invalidate { visit, change: None });
        send.send(ordinary(2));
        send.send(ordinary(3));
        assert!(matches!(interrupted(Some(visit), &mut commands),
            Break(Some(ClipboardCommand::Read(grant))) if grant.notice.sequence == 2));
        assert!(interrupted(None, &mut commands).is_continue());
        assert!(matches!(commands.try_recv(), Ok(ClipboardCommand::Read(grant)) if grant.notice.sequence == 3));
    }
}
