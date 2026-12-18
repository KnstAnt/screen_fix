use std::{
    ffi::OsStr,
    mem::size_of,
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::{
        Arc, mpsc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use screen_fix_elevated::{Authenticated, Cancellation, Failure, LaunchRequest, RecorderBootstrap, Result};
use screen_fix_native_observation::{StaticLease, com::ComApartment};
use screen_fix_protocol::{AttemptId, SessionId};
use crate::platform::windows::controller::SourceDispatch;
use super::{super::wide, visit::matches_target};

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, GetLastError, INVALID_HANDLE_VALUE},
    UI::{
        Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

const CONSENT: Duration = Duration::from_secs(60);
const READINESS: Duration = screen_fix_elevated::READINESS;
const POLL: Duration = Duration::from_millis(25);

static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
enum Phase {
    Consent(Instant),
    Binding(Instant),
}

impl Phase {
    fn check(self, now: Instant) -> Result<()> {
        match self {
            Self::Consent(at) if now >= at => Err(Failure::ConsentDeadline),
            Self::Binding(at) if now >= at => Err(Failure::ReadinessDeadline),
            _ => Ok(()),
        }
    }
}

enum LaunchEvent {
    Binding(Instant),
    Complete(Result<Authenticated>),
}

/// Whether the consent request was dispatched to the shell.
#[repr(u8)]
#[derive(Clone, Copy)]
enum Dispatch {
    Before,
    Dispatched,
    Cancelled,
}

/// A `Dispatch` shared between the launch owner and the shell worker.
struct DispatchState(AtomicU8);

impl DispatchState {
    fn new() -> Self {
        Self(AtomicU8::new(Dispatch::Before as u8))
    }

    fn store(&self, state: Dispatch) {
        self.0.store(state as u8, Ordering::Release);
    }

    /// Move from `current` to `next`; false if the state was not `current`.
    fn advance(&self, current: Dispatch, next: Dispatch) -> bool {
        self.0.compare_exchange(current as u8, next as u8, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    fn begin(&self, validate: impl FnOnce() -> Result<()>) -> Result<()> {
        if !self.advance(Dispatch::Before, Dispatch::Dispatched) {
            return Err(Failure::Cancelled);
        }
        // Recheck after winning the reservation, before entering Windows.
        // A failed check must not count as a dispatched consent prompt.
        let result = validate();
        if result.is_err() { self.advance(Dispatch::Dispatched, Dispatch::Cancelled); }
        result
    }

    fn is(&self, state: Dispatch) -> bool {
        self.0.load(Ordering::Acquire) == state as u8
    }
}

struct Permit {
    cancellation: Cancellation,
    dispatch: DispatchState,
    consent_until: Instant,
}

impl Permit {
    fn cancel(&self) {
        self.dispatch.store(Dispatch::Cancelled);
        self.cancellation.cancel();
    }

    fn begin_dispatch(&self, source: &SourceDispatch) -> Result<()> {
        Phase::Consent(self.consent_until).check(Instant::now())?;
        self.dispatch.begin(|| {
            Phase::Consent(self.consent_until).check(Instant::now())?;
            self.cancellation.check()?;
            source.check()
        })
    }
}

pub(super) enum LaunchStatus {
    AwaitingConsent,
    Authenticating,
    Complete { authenticating: bool, result: Result<(Authenticated, Instant)> },
}

pub(super) struct Ticket {
    permit: Arc<Permit>,
    events: Option<mpsc::Receiver<LaunchEvent>>,
    phase: Phase,
}

impl Ticket {
    /// A controller must close capture admission before asking Windows for consent.
    pub(super) fn start(attempt: AttemptId, session: SessionId, source: SourceDispatch) -> Result<Self> {
        let flight = Arc::new(StaticLease::claim(&IN_FLIGHT).ok_or(Failure::Busy)?);
        let consent_until = Instant::now() + CONSENT;
        let permit = Arc::new(Permit {
            cancellation: Cancellation::new()?,
            dispatch: DispatchState::new(),
            consent_until,
        });
        let (send, events) = mpsc::sync_channel(2);
        let owner = Arc::clone(&permit);
        thread::Builder::new().name("elevated-attachment".into()).spawn(crate::devlog::inherit(move || {
            let result = attach(&owner, &send, &flight, attempt, session, source);
            let _ = send.try_send(LaunchEvent::Complete(result));
        })).map_err(|_| Failure::Supervisor)?;
        Ok(Self { permit, events: Some(events), phase: Phase::Consent(consent_until) })
    }

    pub(super) fn poll(&mut self) -> LaunchStatus {
        let Some(events) = &self.events else {
            return LaunchStatus::Complete { authenticating: false, result: Err(Failure::Cancelled) };
        };
        let observed = Instant::now();
        let result = loop {
            match events.try_recv() {
                Ok(LaunchEvent::Binding(returned)) => {
                    self.phase = Phase::Binding(returned + READINESS);
                }
                Ok(LaunchEvent::Complete(result)) => break result.and_then(|binding| {
                    self.permit.cancellation.check()?;
                    self.phase.check(Instant::now())?;
                    binding.ensure_live()?;
                    let Phase::Binding(until) = self.phase else { return Err(Failure::Protocol); };
                    Ok((binding, until))
                }),
                Err(mpsc::TryRecvError::Disconnected) => break Err(Failure::Supervisor),
                Err(mpsc::TryRecvError::Empty) => {
                    if let Err(failure) = self.phase.check(observed) {
                        self.permit.cancel();
                        break Err(failure);
                    }
                    return match self.phase {
                        Phase::Consent(_) => LaunchStatus::AwaitingConsent,
                        Phase::Binding(_) => LaunchStatus::Authenticating,
                    };
                }
            }
        };
        self.events = None;
        LaunchStatus::Complete { authenticating: matches!(self.phase, Phase::Binding(_)), result }
    }

    fn cancel(&mut self) {
        self.permit.cancel();
        self.events = None;
    }

    pub(super) fn withdraw_undispatched(&self) -> bool {
        let permit = &self.permit;
        if permit.dispatch.advance(Dispatch::Before, Dispatch::Cancelled) {
            permit.cancellation.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn was_dispatched(&self) -> bool {
        self.permit.dispatch.is(Dispatch::Dispatched)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) { self.cancel(); }
}

fn attach(permit: &Arc<Permit>, events: &mpsc::SyncSender<LaunchEvent>, flight: &Arc<StaticLease>, attempt: AttemptId, session: SessionId, source: SourceDispatch) -> Result<Authenticated> {
    source.check()?;
    permit.cancellation.check()?;
    let (bootstrap, request) = RecorderBootstrap::prepare(attempt, session, &permit.cancellation, permit.consent_until)?;
    let (sender, receiver) = mpsc::sync_channel(1);

    // The nested shell worker only keeps the fixed launch request, its guards,
    // the target proof, dispatch permit and one-flight latch. It never owns a pipe or
    // an attachment. A consent dialog can outlive this preparation owner.
    let shell_flight = Arc::clone(flight);
    let shell_permit = Arc::clone(permit);
    let shell_source = Arc::new(source);
    let source = Arc::clone(&shell_source);
    thread::Builder::new().name("elevated-consent".into()).spawn(crate::devlog::inherit(move || {
        match ComApartment::initialize(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) {
            Ok(apartment) => {
                let outcome = shell(request, &shell_permit, &shell_source);
                let _ = sender.send(outcome);
                drop(shell_flight);
                drop(apartment);
            }
            Err(_) => {
                let _ = sender.send(Err(Failure::ConsentLaunch));
            }
        }
    })).map_err(|_| Failure::Supervisor)?;

    let (child, returned) = loop {
        if source.stopped() { return Err(Failure::Cancelled); }
        permit.cancellation.check()?;
        if let Ok(outcome) = receiver.try_recv() {
            break outcome?;
        }
        Phase::Consent(permit.consent_until).check(Instant::now())?;
        let remaining = permit.consent_until.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining.min(POLL)) {
            Ok(outcome) => break outcome?,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Failure::ConsentLaunch),
        }
    };
    Phase::Consent(permit.consent_until).check(returned)?;
    permit.cancellation.check()?;
    events.try_send(LaunchEvent::Binding(returned)).map_err(|_| Failure::Cancelled)?;
    Phase::Binding(returned + READINESS).check(Instant::now())?;
    #[cfg(feature = "dev-log")]
    let watch = child.try_clone().ok();
    let result = bootstrap.authenticate(child, returned, &permit.cancellation);
    #[cfg(feature = "dev-log")]
    if let (Err(failure), Some(watch)) = (&result, watch) {
        log_collector_exit(*failure, &watch);
    }
    result
}

/// Sample an already terminated collector without delaying failure delivery.
#[cfg(feature = "dev-log")]
fn log_collector_exit(failure: Failure, process: &OwnedHandle) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::{GetExitCodeProcess, WaitForSingleObject}};
    let handle = process.as_raw_handle();
    let mut code = 0;
    let exit_code = (unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0
        && unsafe { GetExitCodeProcess(handle, &mut code) } != 0).then_some(code);
    crate::devlog::devlog!("elevated", "authentication failed failure={failure:?} collector_exit_code={exit_code:?}");
}

fn shell(request: LaunchRequest, permit: &Permit, source: &SourceDispatch) -> Result<(OwnedHandle, Instant)> {
    let exe = wide(request.executable().as_os_str());
    let cwd = wide(request.directory().as_os_str());
    let verb = wide(OsStr::new("runas"));
    let arguments = request.arguments();
    let arguments = wide(OsStr::new(&arguments));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: arguments.as_ptr(),
        lpDirectory: cwd.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    source.check()?;
    permit.cancellation.check()?;
    let target_current = matches_target(source.target());
    source.check()?;
    permit.cancellation.check()?;
    if !target_current? { return Err(Failure::TargetChanged); }
    permit.begin_dispatch(source)?;
    let success = unsafe { ShellExecuteExW(&mut info) } != 0;
    let error = if success { 0 } else { unsafe { GetLastError() } };
    let returned = Instant::now();
    let handle = if info.hProcess.is_null() || info.hProcess == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(unsafe { OwnedHandle::from_raw_handle(info.hProcess) })
    };
    // COM teardown can execute external providers. The caller observes the
    // actual shell return timestamp and does not wait for this apartment.
    let result = if success {
        handle.map(|handle| (handle, returned)).ok_or(Failure::ConsentLaunch)
    } else if error == ERROR_CANCELLED {
        Err(Failure::ConsentDenied)
    } else {
        Err(Failure::ConsentLaunch)
    };
    // The shell worker forwards this value before uninitializing its apartment.
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withdrawal_before_or_during_dispatch_prevents_consent() {
        let before = DispatchState::new();
        assert!(before.advance(Dispatch::Before, Dispatch::Cancelled));
        assert!(matches!(before.begin(|| panic!("withdrawn")), Err(Failure::Cancelled)));

        let during = DispatchState::new();
        assert!(matches!(during.begin(|| Err(Failure::Cancelled)), Err(Failure::Cancelled)));
        assert!(during.is(Dispatch::Cancelled));
        assert!(during.begin(|| Ok(())).is_err());

        let sent = DispatchState::new();
        assert!(sent.begin(|| Ok(())).is_ok());
        assert!(!sent.advance(Dispatch::Before, Dispatch::Cancelled));
        assert!(sent.is(Dispatch::Dispatched));
    }
}
