//! The startup countdown and the admission check that precedes Start.

use std::{sync::mpsc::{self, Receiver, SyncSender, TryRecvError}, time::Duration};

use super::super::pipeline::channel;

use crate::{
    CaptureError,
    devlog::devlog,
    package::diagnostics::FailureComponent,
    platform::windows::preflight::{ForegroundApproval, ForegroundCheck, NotApproved},
    protocol::SourceFailureReason,
    session::{fault::FaultReport, PauseReason, SourceFailure, SourceStage, StartupStep},
};

use super::{
    CONTROL_WAIT, Controller, controller_qpc, disk, failure,
    facts::Facts,
    lifecycle::Lifecycle,
    source::{SelectedSource, prepare_source, receive_source_failure},
    worker::WorkerSession,
};

const COUNTDOWN_SECONDS: u8 = 3;

/// Why the countdown last waited, so that each wait is logged once.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CountdownWait {
    /// A lock, secure desktop or suspend holds the countdown.
    Held,
    /// The countdown ended but a pause reason blocks Start.
    Paused,
    /// The countdown ended with a window other than the approved application
    /// in front, for the last logged reason; Start waits until the approved
    /// application is in front.
    Foreground(NotApproved),
}

impl CountdownWait {
    pub(super) fn holds_countdown(reason: PauseReason) -> bool {
        matches!(reason, PauseReason::LockScreen | PauseReason::SecureDesktop | PauseReason::Sleep)
    }

    fn take_released(wait: &mut Option<Self>, paused: bool) -> bool {
        if paused || !matches!(*wait, Some(Self::Held | Self::Paused)) { return false; }
        *wait = None;
        true
    }

    fn cancel_blocked_check(self, lifecycle: &Lifecycle, pending: &mut Option<Receiver<Result<ForegroundCheck, CaptureError>>>) {
        if matches!(self, Self::Held | Self::Paused) && pending.take().is_some()
            && let Some(requests) = lifecycle.startup_checks.get()
        {
            requests.send(None);
        }
    }
}

/// The result of one attempt to start after the countdown.
enum StartStep {
    /// Revisit the controller loop at once.
    Revisit,
    /// Wait for the admission check or the source selection.
    Pending,
    /// Start ran; the countdown is over.
    Started,
}

pub(in crate::platform::windows) type CheckReply = SyncSender<Result<ForegroundCheck, CaptureError>>;

impl WorkerSession {
    pub(in crate::platform::windows) fn connect_startup_checks(&self)
        -> Result<channel::Receiver<Option<CheckReply>>, super::super::ProbeError> {
        let (send, receive) = channel::channel_with_capacity(Default::default(), 1);
        self.lifecycle.startup_checks.set(send).map_err(|_| super::super::unavailable("Duplicate startup check receiver"))?;
        if self.closing() || self.started() {
            self.lifecycle.close_startup_checks();
        }
        Ok(receive)
    }

    pub(in crate::platform::windows) fn verify_startup(&self, requests: &mut channel::Receiver<Option<CheckReply>>,
        check: impl FnOnce() -> Result<ForegroundCheck, CaptureError>,
    ) {
        if let Ok(Some(reply)) = requests.try_recv() && !requests.is_closed() && !self.closing() {
            let _ = reply.try_send(check());
            self.wake();
        }
    }
}

impl Controller<'_> {
    /// Advance the startup countdown. `None` revisits the controller loop at once;
    /// otherwise the bounded wait before the next step.
    pub(super) fn advance_countdown(&mut self) -> Result<Option<Duration>, CaptureError> {
        let Some(begin) = self.countdown else {
            return Ok(Some(CONTROL_WAIT));
        };
        let (held, low_disk, paused, reasons) = {
            let facts = &*self.facts;
            let reasons = &facts.pause.reasons;
            (reasons.iter().copied().any(CountdownWait::holds_countdown),
                reasons.contains(&PauseReason::LowDisk), !reasons.is_empty(),
                crate::devlog::ENABLED.then(|| format!("{reasons:?}")))
        };
        // A lock, secure desktop or suspend holds the countdown at its full
        // length: the approved application must be in front when it ends.
        if held {
            if self.begin_wait(CountdownWait::Held) {
                devlog!("session", "countdown held reasons={}", reasons.unwrap_or_default());
            }
            self.facts.status.countdown_seconds = None;
            return Ok(Some(CONTROL_WAIT));
        }
        let now = controller_qpc()?;
        let begin = if CountdownWait::take_released(&mut self.countdown_wait, paused) {
            self.countdown = Some(now);
            devlog!("session", "countdown restarted");
            now
        } else { begin };
        let elapsed = u64::try_from(now.ticks_since(begin))
            .map_err(|_| failure("Count down to recording", "QPC moved backward during the countdown."))?;
        let remaining = Duration::from_secs(u64::from(COUNTDOWN_SECONDS)).saturating_sub(self.frequency.duration(elapsed));
        if !remaining.is_zero() {
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            self.facts.status.countdown_seconds = Some(u8::try_from(seconds).unwrap_or(COUNTDOWN_SECONDS));
            // Use a bounded wait and let the next QPC read decide when Start occurs.
            return Ok(Some(CONTROL_WAIT.min(remaining)));
        }
        if low_disk {
            return Err(startup_disk_error());
        }
        if paused {
            if self.begin_wait(CountdownWait::Paused) {
                devlog!("session", "start blocked by a pause reasons={}", reasons.unwrap_or_default());
            }
            self.facts.status.countdown_seconds = None;
            return Ok(Some(CONTROL_WAIT));
        }
        Ok(match self.start_when_admitted()? {
            StartStep::Revisit => None,
            StartStep::Pending => Some(CONTROL_WAIT),
            StartStep::Started => {
                self.countdown = None;
                Some(CONTROL_WAIT)
            }
        })
    }

    /// Start once the countdown has ended: after the startup admission check, or,
    /// for an approved elevated target, once its source is ready.
    fn start_when_admitted(&mut self) -> Result<StartStep, CaptureError> {
        let lifecycle = self.lifecycle;
        let (checked, selected) = {
            let facts = &mut *self.facts;
            if facts.source.startup_target.is_some() {
                prepare_source(self.lifecycle, facts)?;
                (None, facts.source.ready.take())
            } else {
                (poll_admission_check(lifecycle, facts, &mut self.admission_reply), None)
            }
        };
        match (checked, selected) {
            (Some(checked), _) => self.start_checked(checked),
            (None, Some(selected)) => self.start_selected(selected),
            (None, None) => Ok(StartStep::Pending),
        }
    }

    /// Act on the startup admission check: an ordinary target starts at once, an
    /// elevated target first prepares its source.
    /// An unapproved foreground holds Start until a retry finds the approved
    /// application in front; that retry then starts at once.
    fn start_checked(&mut self, checked: Result<ForegroundCheck, CaptureError>) -> Result<StartStep, CaptureError> {
        let lifecycle = self.lifecycle;
        if lifecycle.stop_requested() {
            return Ok(StartStep::Revisit);
        }
        let checked = match checked {
            Ok(ForegroundCheck::NotApproved(reason, launcher_child)) => {
                let previous = self.countdown_wait;
                if self.begin_wait(CountdownWait::Foreground(reason)) {
                    devlog!("session", "start waiting for the approved application in front reason={reason}");
                    self.facts.status.startup = StartupStep::AwaitingApprovedApplication;
                } else if previous != Some(CountdownWait::Foreground(reason)) {
                    // Logged on a change of reason or hints, not on every retry.
                    devlog!("session", "approved application still not in front reason={reason}");
                }
                // The child's path reaches only the Recorder's status (A7.5).
                // The offer stays for the rest of the wait once a launcher child
                // was seen: reaching the Recorder's own "Stop and also approve"
                // button passes through other windows (taskbar, Alt+Tab, the
                // Recorder itself), which must not withdraw it. A newer child
                // replaces it; the wait's end clears it.
                if let Some(child) = launcher_child {
                    let facts = &mut *self.facts;
                    if facts.status.launcher_child.as_ref() != Some(&child) {
                        facts.status.launcher_child = Some(child);
                    }
                }
                return Ok(StartStep::Pending);
            }
            Ok(ForegroundCheck::Approved(approved)) => {
                if matches!(self.countdown_wait.take(), Some(CountdownWait::Foreground(_))) {
                    devlog!("session", "approved application wait ended outcome=approved");
                    self.facts.status.launcher_child = None;
                }
                Ok(approved)
            }
            Err(error) => Err(error),
        };
        match &checked {
            Ok(approved) => devlog!("session", "startup admission approved elevated_target={}", approved.elevated().is_some()),
            Err(error) => devlog!("session", "startup admission refused component={} operation={:?} native_code={} message={:?} source_failure={:?}",
                error.failure().component().label(), error.operation(), crate::devlog::native_code(error.failure().native_code()), error.to_string(),
                error.source_failure()),
        }
        let approved = match checked {
            Ok(approved) => approved,
            Err(error) => {
                let facts = &mut *self.facts;
                if lifecycle.stop_requested() {
                    return Ok(StartStep::Revisit);
                }
                if let Some(failure) = error.source_failure()
                    && !commit_startup_source_failure(lifecycle, facts, failure)
                {
                    return Ok(StartStep::Revisit);
                }
                return Err(error);
            }
        };
        if !start_disk_available(self.facts) {
            return Err(startup_disk_error());
        }
        if !approved.still_current() {
            if approved.elevated().is_some() {
                let facts = &mut *self.facts;
                return startup_target_changed(lifecycle, facts, SourceStage::Foreground);
            }
            return Err(failure("Verify approved foreground",
                "The approved foreground window changed before recording started. Retry and keep the application in front."));
        }
        if approved.elevated().is_some() {
            let facts = &mut *self.facts;
            facts.source.startup_target = Some(approved);
            prepare_source(self.lifecycle, facts)?;
            return Ok(StartStep::Pending);
        }
        Ok(if self.start(None)? { StartStep::Started } else { StartStep::Revisit })
    }

    /// Record `wait` as the countdown's current wait; true when it begins. A
    /// lock or pause that interrupts the foreground wait ends it.
    pub(super) fn begin_wait(&mut self, wait: CountdownWait) -> bool {
        let previous = self.countdown_wait.replace(wait);
        wait.cancel_blocked_check(self.lifecycle, &mut self.admission_reply);
        let waiting = |wait: Option<CountdownWait>| matches!(wait, Some(CountdownWait::Foreground(_)));
        if waiting(previous) && !waiting(Some(wait)) {
            devlog!("session", "approved application wait ended outcome=interrupted");
            let facts = &mut *self.facts;
            facts.status.startup = StartupStep::VerifyingAdmission;
            facts.status.launcher_child = None;
        }
        previous.as_ref().map(std::mem::discriminant) != Some(std::mem::discriminant(&wait))
    }

    /// Log the end of a foreground wait that Stop or the worker's exit ends.
    pub(super) fn end_wait(&mut self, stop_requested: bool) {
        if matches!(self.countdown_wait.take(), Some(CountdownWait::Foreground(_))) {
            devlog!("session", "approved application wait ended outcome={}",
                if stop_requested { "cancelled" } else { "stopped" });
        }
    }

    /// Start with the elevated source selected for the approved startup target.
    fn start_selected(&mut self, selected: SelectedSource) -> Result<StartStep, CaptureError> {
        let lifecycle = self.lifecycle;
        let live = {
            let facts = &*self.facts;
            facts.source.startup_target.as_ref().and_then(ForegroundApproval::elevated) == selected.approval.elevated()
                && start_disk_available(facts)
        };
        if !live || !selected.current() {
            let facts = &mut *self.facts;
            if lifecycle.stop_requested() {
                return Ok(StartStep::Revisit);
            }
            if !start_disk_available(facts) {
                return Err(startup_disk_error());
            }
            return startup_target_changed(lifecycle, facts, SourceStage::Readiness);
        }
        Ok(if self.start(Some(selected))? { StartStep::Started } else { StartStep::Revisit })
    }
}

/// Request the startup admission check, and take its result when it has finished.
fn poll_admission_check(lifecycle: &Lifecycle, facts: &mut Facts,
    pending: &mut Option<Receiver<Result<ForegroundCheck, CaptureError>>>,
) -> Option<Result<ForegroundCheck, CaptureError>> {
    if let Some(reply) = pending {
        let result = match reply.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(failure("Check startup admission", "The foreground verifier stopped.")),
        };
        *pending = None;
        return Some(result);
    }
    let requests = lifecycle.startup_checks.get()?;
    let (reply, result) = mpsc::sync_channel(1);
    requests.send(Some(reply));
    lifecycle.pipeline_notify().wake_buffer();
    *pending = Some(result);
    if !matches!(facts.status.startup, StartupStep::AwaitingApprovedApplication) {
        facts.status.startup = StartupStep::VerifyingAdmission;
    }
    facts.status.countdown_seconds = None;
    None
}

/// The elevated startup target changed before Start. The failure is reported
/// only when it latches Stop first; otherwise the controller loop revisits.
fn startup_target_changed(lifecycle: &Lifecycle, facts: &mut Facts, stage: SourceStage) -> Result<StartStep, CaptureError> {
    let failure = SourceFailure {
        stage, reason: SourceFailureReason::TargetChanged, admitted: false, native: None, token_identity: None,
    };
    if !commit_startup_source_failure(lifecycle, facts, failure) {
        return Ok(StartStep::Revisit);
    }
    Err(CaptureError::elevated(failure))
}

fn commit_startup_source_failure(lifecycle: &Lifecycle, facts: &mut Facts, failure: SourceFailure) -> bool {
    if lifecycle.session_ending() || !lifecycle.latch_stop("startup source failure") {
        return false;
    }
    if lifecycle.first_source_failure.set(failure).is_ok() {
        receive_source_failure(lifecycle, facts);
        facts.record_fault(FaultReport::attempt(&CaptureError::elevated(failure)));
    }
    true
}

fn startup_disk_error() -> CaptureError {
    CaptureError::owned(FailureComponent::Controller, "Verify startup disk space", None, format!(
        "The recording output volume no longer reports at least {} GB free. Free space or pick another folder, then retry.",
        disk::START_MINIMUM_GB,
    ))
}

/// The startup volume still has the free space that Start requires.
fn start_disk_available(facts: &Facts) -> bool {
    facts.status.disk_available_bytes.is_some_and(|bytes| bytes >= disk::START_MINIMUM)
}

#[cfg(test)]
mod admission_channel_tests {
    use super::*;

    #[test]
    fn discarded_reply_cannot_admit_the_next_request() {
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let mut requests = session.connect_startup_checks().ok().unwrap();
        let lifecycle = &session.lifecycle;
        let mut facts = lifecycle.lock();
        let mut pending = None;
        assert!(poll_admission_check(lifecycle, &mut facts, &mut pending).is_none());
        let old = requests.try_recv().ok().flatten().unwrap();
        CountdownWait::Held.cancel_blocked_check(lifecycle, &mut pending);
        assert!(matches!(requests.try_recv(), Ok(None)));
        assert!(poll_admission_check(lifecycle, &mut facts, &mut pending).is_none());
        assert!(old.try_send(Ok(ForegroundCheck::NotApproved(NotApproved::OwnWindow, None))).is_err());
        let current = requests.try_recv().ok().flatten().unwrap();
        assert!(current.try_send(Ok(ForegroundCheck::NotApproved(NotApproved::ExpectedMismatch, None))).is_ok());
        assert!(matches!(poll_admission_check(lifecycle, &mut facts, &mut pending),
            Some(Ok(ForegroundCheck::NotApproved(NotApproved::ExpectedMismatch, None)))));
    }

    #[test]
    fn pause_discards_first_check_while_it_is_still_queued() {
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let mut requests = session.connect_startup_checks().ok().unwrap();
        let lifecycle = &session.lifecycle;
        let mut pending = None;
        assert!(poll_admission_check(lifecycle, &mut lifecycle.lock(), &mut pending).is_none());
        CountdownWait::Paused.cancel_blocked_check(lifecycle, &mut pending);
        assert!(pending.is_none());
        assert!(matches!(requests.try_recv(), Ok(None)));
        assert!(poll_admission_check(lifecycle, &mut lifecycle.lock(), &mut pending).is_none());
        assert!(matches!(requests.try_recv(), Ok(Some(_))));
    }

    #[test]
    fn countdown_restarts_once_after_all_holds_clear() {
        for reason in [PauseReason::LockScreen, PauseReason::SecureDesktop, PauseReason::Sleep] {
            assert!(CountdownWait::holds_countdown(reason));
        }
        for blocked in [CountdownWait::Held, CountdownWait::Paused] {
            let mut wait = Some(blocked);
            assert!(!CountdownWait::take_released(&mut wait, true));
            assert!(CountdownWait::take_released(&mut wait, false));
            assert!(!CountdownWait::take_released(&mut wait, false));
        }
        let mut waiting = Some(CountdownWait::Foreground(NotApproved::OwnWindow));
        assert!(!CountdownWait::take_released(&mut waiting, false));
    }

    #[test]
    fn session_end_cancels_both_late_attachment_and_queued_verification() {
        for late in [true, false] {
            let session = WorkerSession::still_fixture(std::env::temp_dir());
            let end = || {
                session.lifecycle.environment.session_end.get_or_init(|| super::super::environment::SessionEnd {
                    started: std::time::Instant::now(), cutoff: Ok(crate::protocol::QpcTick(1)),
                });
            };
            if late { end(); }
            let mut requests = session.connect_startup_checks().ok().unwrap();
            if late {
                assert!(requests.is_closed());
                continue;
            }
            let mut pending = None;
            assert!(poll_admission_check(&session.lifecycle, &mut session.lifecycle.lock(), &mut pending).is_none());
            end();
            session.verify_startup(&mut requests, || panic!("foreground check ran during session end"));
            assert!(matches!(pending.unwrap().try_recv(), Err(TryRecvError::Disconnected)));
        }
    }

    #[test]
    fn stop_discards_a_startup_check_before_execution() {
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let mut requests = session.connect_startup_checks().ok().unwrap();
        let mut pending = None;
        assert!(poll_admission_check(&session.lifecycle, &mut session.lifecycle.lock(), &mut pending).is_none());
        session.request_stop();
        session.verify_startup(&mut requests, || panic!("foreground check ran after Stop"));
        assert!(matches!(pending.unwrap().try_recv(), Err(TryRecvError::Disconnected)));
    }
}
