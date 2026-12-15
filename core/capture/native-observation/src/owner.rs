//! Startup and shutdown of a native owner thread.
//!
//! An owner thread reports once that it is ready, with its thread ID, or why
//! it could not start. The starter waits at most [`STARTUP_WAIT`] for that
//! report.
//!
//! Join rule: after a failed start or a failed stop, the starter joins the
//! thread only when the thread is scoped, that is, when it reads a capture
//! scope the caller must outlive. Such a thread must end before the caller
//! reports, even though the join can block. An unscoped thread is left to
//! end on its own, so a stuck thread cannot hang its starter.

use std::{
    io,
    cell::Cell,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT},
};

/// The longest wait for an owner thread's startup report.
pub const STARTUP_WAIT: Duration = Duration::from_secs(2);

/// Why an owner thread did not start.
#[derive(Debug)]
pub enum StartupError<E> {
    /// The thread could not be created.
    Spawn(io::Error),
    /// The thread reported this failure.
    Failed(E),
    /// No report arrived within [`STARTUP_WAIT`], or the thread ended without one.
    Timeout,
}

use crate::fifo;

/// The owner thread's side of the startup report.
pub struct Startup<T, E> {
    report: Cell<Option<fifo::Sender<Result<(u32, T), E>>>>,
}

impl<T, E> Startup<T, E> {
    /// Report that the thread is ready, with its thread ID and `value`. False
    /// when the starter no longer waits; the thread then ends without serving.
    pub fn ready(&self, value: T) -> bool {
        let thread_id = unsafe { GetCurrentThreadId() };
        let Some(report) = self.report.take() else { return false };
        !matches!(report.send_counted(Ok((thread_id, value)), |_| ()), fifo::Delivery::Closed)
    }

    /// Report why the thread could not start.
    pub fn fail(&self, error: E) {
        if let Some(report) = self.report.take() { report.send(Err(error)); }
    }
}

/// A started owner thread.
pub struct OwnerThread<R> {
    pub thread_id: u32,
    pub handle: JoinHandle<R>,
    /// Whether a failed stop joins the thread (see the module's join rule).
    join_on_failure: bool,
}

/// Start the owner thread `name` running `body`, and wait for its startup
/// report. On failure, `on_failure` runs first; then the thread is joined if
/// `join_on_failure` (see the module's join rule).
pub fn spawn<T, R, E>(
    name: &str,
    join_on_failure: bool,
    on_failure: impl FnOnce(),
    body: impl FnOnce(Startup<T, E>) -> R + Send + 'static,
) -> Result<(OwnerThread<R>, T), StartupError<E>>
where
    T: Send + 'static,
    R: Send + 'static,
    E: Send + 'static,
{
    let (report, mut initialized) = fifo::channel_with_capacity(Default::default(), 1);
    initialized.bind();
    let startup = Startup { report: Cell::new(Some(report)) };
    let handle = thread::Builder::new().name(name.into()).spawn(move || body(startup))
        .map_err(StartupError::Spawn)?;
    let deadline = Instant::now() + STARTUP_WAIT;
    // Close before reading the last possible report. A racing ready either
    // remains in the FIFO or sees a closed receiver and leaves its native loop.
    let result = loop {
        if Instant::now() >= deadline { initialized.close(); }
        match initialized.try_recv() {
            Ok(report) => break Some(report),
            Err(error) if error.is_closed() => break None,
            Err(_) => initialized.wait(Some(deadline)),
        }
    };
    drop(initialized);
    match result {
        Some(Ok((thread_id, value))) => Ok((OwnerThread { thread_id, handle, join_on_failure }, value)),
        result => {
            on_failure();
            if join_on_failure { let _ = handle.join(); }
            Err(match result {
                Some(Err(error)) => StartupError::Failed(error),
                Some(Ok(_)) | None => StartupError::Timeout,
            })
        }
    }
}

impl<R> OwnerThread<R> {
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Post `WM_QUIT` to the thread, unless it already ended, and join it.
    /// A failed post returns its error; the thread is then joined only if
    /// it is scoped (see the module's join rule).
    pub fn post_quit_and_join(self) -> io::Result<thread::Result<R>> {
        // The thread has a message queue once it reported ready.
        if !self.handle.is_finished() && unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) } == 0 {
            let error = io::Error::last_os_error();
            if self.join_on_failure { let _ = self.handle.join(); }
            return Err(error);
        }
        Ok(self.handle.join())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_close_preserves_only_a_report_already_sent() {
        for early in [true, false] {
            let (send, mut receive) = fifo::channel_with_capacity(Default::default(), 1);
            let startup = Startup::<u32, ()> { report: Cell::new(Some(send)) };
            if !early { receive.close(); }
            assert_eq!(startup.ready(7), early);
            startup.fail(());
            receive.close();
            assert_eq!(receive.try_recv().ok().map(|r| r.unwrap().1), early.then_some(7));
            assert!(receive.is_drained());
        }
    }
}
