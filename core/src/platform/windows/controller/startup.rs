//! The startup countdown and the admission check that precedes Start.

use std::{sync::PoisonError, time::Duration};

use crate::{
    CaptureError,
    devlog::devlog,
    package::diagnostics::FailureComponent,
    platform::windows::preflight::{ForegroundApproval, ForegroundCheck, NotApproved},
    protocol::SourceFailureReason,
    session::{PauseReason, SessionPhase, SourceFailure, SourceStage, StartupStep},
};

use super::{
    CONTROL_WAIT, Controller, controller_qpc, disk, failure,
    facts::{AdmissionCheck, Facts},
    lifecycle::Lifecycle,
    source::{SelectedSource, prepare_source, set_source_failure},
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

/// The result of one attempt to start after the countdown.
enum StartStep {
    /// Revisit the controller loop at once.
    Revisit,
    /// Wait for the admission check or the source selection.
    Pending,
    /// Start ran; the countdown is over.
    Started,
}

impl WorkerSession {
    /// Run the startup admission check on each request of the controller. An
    /// unapproved foreground leaves the check open for a retry.
    pub(in crate::platform::windows) fn verify_startup(
        &self, mut check: impl FnMut() -> Result<ForegroundCheck, CaptureError>,
    ) {
        loop {
            let mut facts = self.lifecycle.lock();
            while !matches!(facts.admission_check, AdmissionCheck::Requested)
                && facts.status.phase == SessionPhase::Starting
                && !self.lifecycle.stop_requested()
            {
                facts = self.lifecycle.changed.wait(facts).unwrap_or_else(PoisonError::into_inner);
            }
            if facts.status.phase != SessionPhase::Starting || self.lifecycle.stop_requested() {
                return;
            }
            facts.admission_check = AdmissionCheck::Running;
            let generation = facts.admission_generation;
            drop(facts);
            let result = check();
            let mut facts = self.lifecycle.lock();
            if facts.admission_generation != generation {
                // A lock or pause discarded this request: the result never admits.
                continue;
            }
            let retry = matches!(result, Ok(ForegroundCheck::NotApproved(..)));
            facts.admission_check = AdmissionCheck::Finished(result);
            drop(facts);
            self.wake();
            if !retry {
                return;
            }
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
            let facts = self.lifecycle.lock();
            let reasons = &facts.pause.reasons;
            (reasons.iter().any(|reason| matches!(reason,
                PauseReason::LockScreen | PauseReason::SecureDesktop | PauseReason::Sleep)),
                reasons.contains(&PauseReason::LowDisk), !reasons.is_empty(),
                crate::devlog::ENABLED.then(|| format!("{reasons:?}")))
        };
        // A lock, secure desktop or suspend holds the countdown at its full
        // length: the approved application must be in front when it ends.
        if held {
            if self.begin_wait(CountdownWait::Held) {
                devlog!("session", "countdown held reasons={}", reasons.unwrap_or_default());
            }
            self.countdown = Some(controller_qpc()?);
            self.lifecycle.lock().status.countdown_seconds = None;
            return Ok(Some(CONTROL_WAIT));
        }
        let elapsed = u64::try_from(controller_qpc()?.ticks_since(begin))
            .map_err(|_| failure("Count down to recording", "QPC moved backward during the countdown."))?;
        let remaining = Duration::from_secs(u64::from(COUNTDOWN_SECONDS)).saturating_sub(self.frequency.duration(elapsed));
        if !remaining.is_zero() {
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            self.lifecycle.lock().status.countdown_seconds = Some(u8::try_from(seconds).unwrap_or(COUNTDOWN_SECONDS));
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
            self.lifecycle.lock().status.countdown_seconds = None;
            return Ok(Some(CONTROL_WAIT));
        }
        if matches!(self.countdown_wait, Some(CountdownWait::Held | CountdownWait::Paused)) {
            self.countdown_wait = None;
            devlog!("session", "countdown continues");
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
            let mut facts = lifecycle.lock();
            if facts.source.startup_target.is_some() {
                prepare_source(&mut facts)?;
                (None, facts.source.ready.take())
            } else {
                (poll_admission_check(lifecycle, &mut facts), None)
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
                    lifecycle.lock().status.startup = StartupStep::AwaitingApprovedApplication;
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
                    let mut facts = lifecycle.lock();
                    if facts.status.launcher_child.as_ref() != Some(&child) {
                        facts.status.launcher_child = Some(child);
                    }
                }
                return Ok(StartStep::Pending);
            }
            Ok(ForegroundCheck::Approved(approved)) => {
                if matches!(self.countdown_wait.take(), Some(CountdownWait::Foreground(_))) {
                    devlog!("session", "approved application wait ended outcome=approved");
                    lifecycle.lock().status.launcher_child = None;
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
                let mut facts = lifecycle.lock();
                if lifecycle.stop_requested() {
                    return Ok(StartStep::Revisit);
                }
                if let Some(failure) = error.source_failure()
                    && !commit_startup_source_failure(lifecycle, &mut facts, failure)
                {
                    return Ok(StartStep::Revisit);
                }
                return Err(error);
            }
        };
        if !start_disk_available(&lifecycle.lock()) {
            return Err(startup_disk_error());
        }
        if !approved.still_current() {
            if approved.elevated().is_some() {
                let mut facts = lifecycle.lock();
                return startup_target_changed(lifecycle, &mut facts, SourceStage::Foreground);
            }
            return Err(failure("Verify approved foreground",
                "The approved foreground window changed before recording started. Retry and keep the application in front."));
        }
        if approved.elevated().is_some() {
            let mut facts = lifecycle.lock();
            facts.source.startup_target = Some(approved);
            prepare_source(&mut facts)?;
            return Ok(StartStep::Pending);
        }
        self.start(None)?;
        Ok(StartStep::Started)
    }

    /// Record `wait` as the countdown's current wait; true when it begins. A
    /// lock or pause that interrupts the foreground wait ends it.
    fn begin_wait(&mut self, wait: CountdownWait) -> bool {
        let previous = self.countdown_wait.replace(wait);
        let waiting = |wait: Option<CountdownWait>| matches!(wait, Some(CountdownWait::Foreground(_)));
        if waiting(previous) && !waiting(Some(wait)) {
            devlog!("session", "approved application wait ended outcome=interrupted");
            // Discard a pending or finished retry: the countdown restarts and
            // the next check runs afresh after it.
            let mut facts = self.lifecycle.lock();
            facts.admission_generation = facts.admission_generation.wrapping_add(1);
            facts.admission_check = AdmissionCheck::Idle;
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
    fn start_selected(&self, selected: SelectedSource) -> Result<StartStep, CaptureError> {
        let lifecycle = self.lifecycle;
        let live = {
            let facts = lifecycle.lock();
            facts.source.startup_target.as_ref().and_then(ForegroundApproval::elevated) == selected.approval.elevated()
                && start_disk_available(&facts)
        };
        if !live || !selected.current() {
            let mut facts = lifecycle.lock();
            if lifecycle.stop_requested() {
                return Ok(StartStep::Revisit);
            }
            if !start_disk_available(&facts) {
                return Err(startup_disk_error());
            }
            return startup_target_changed(lifecycle, &mut facts, SourceStage::Readiness);
        }
        self.start(Some(selected))?;
        Ok(StartStep::Started)
    }
}

/// Request the startup admission check, and take its result when it has finished.
fn poll_admission_check(lifecycle: &Lifecycle, facts: &mut Facts) -> Option<Result<ForegroundCheck, CaptureError>> {
    match std::mem::take(&mut facts.admission_check) {
        AdmissionCheck::Idle => {
            facts.admission_check = AdmissionCheck::Requested;
            if !matches!(facts.status.startup, StartupStep::AwaitingApprovedApplication) {
                facts.status.startup = StartupStep::VerifyingAdmission;
            }
            facts.status.countdown_seconds = None;
            lifecycle.changed.notify_all();
            None
        }
        AdmissionCheck::Finished(result) => Some(result),
        pending => {
            facts.admission_check = pending;
            facts.status.countdown_seconds = None;
            None
        }
    }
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
    set_source_failure(facts, failure);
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
