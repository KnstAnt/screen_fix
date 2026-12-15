//! The lifecycle shared by the controller, the recording workers and the UI
//! handle, and the UI's `Control` over it.

#[cfg(test)]
use std::sync::{Mutex, MutexGuard, PoisonError};

use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc, OnceLock,
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use crate::{
    capture::save::{FixtureSave, FixtureSaveError, FixtureSaveResult},
    platform::windows::clock,
    protocol::SaveId,
    session::{AdmissionBoundary, CommandError, PauseReason, SessionCommand},
    util::keep_earlier,
};

use super::{
    MAX_FIXTURE_SAVES,
    environment::{EnvironmentSignals, SUSPEND_BUDGET},
    facts::Facts,
    worker::{FixtureNotice, Receipt},
};

const SESSION_END_CONTROLLER_BUDGET: Duration = Duration::from_millis(3750);

/// Bounded, nonblocking delivery of opening boundaries to the frames owner.
pub(in crate::platform::windows) type FramesOpening = super::super::pipeline::channel::Sender<super::super::video::FramesAdmission>;

pub(super) struct FixtureInbox(pub concurrent_queue::ConcurrentQueue<FixtureNotice>);
impl Default for FixtureInbox {
    fn default() -> Self { Self(concurrent_queue::ConcurrentQueue::bounded(MAX_FIXTURE_SAVES)) }
}

// Disk and controller each replace only their own latest message.
pub(super) struct CorrectionInbox {
    pub disk: concurrent_queue::ConcurrentQueue<super::disk::Sample>,
    pub limits: concurrent_queue::ConcurrentQueue<Option<super::PackageLimits>>,
}

impl Default for CorrectionInbox {
    fn default() -> Self {
        Self {
            disk: concurrent_queue::ConcurrentQueue::bounded(1),
            limits: concurrent_queue::ConcurrentQueue::bounded(1),
        }
    }
}

pub(super) type FixtureOpening = Option<AdmissionBoundary>;

#[derive(Default)]
pub(super) struct Lifecycle {
    pub(super) fixture_opening: OnceLock<super::super::pipeline::channel::Sender<FixtureOpening>>,
    pub(super) fixture_saves: FixtureInbox,
    pub(super) first_source_failure: OnceLock<crate::session::SourceFailure>,
    pub(super) first_attempt: Arc<OnceLock<crate::session::fault::FaultReport>>,
    pub(super) disk_resume: super::disk::ResumeRequests,
    pub(super) corrections: [CorrectionInbox; 4],
    pub(super) origin: Arc<OnceLock<crate::protocol::ClockOrigin>>,
    #[cfg(test)]
    pub(super) facts: Mutex<Facts>,
    pub(super) pipeline: OnceLock<Arc<super::super::pipeline::Pipeline>>,
    pub(super) startup_checks: OnceLock<super::super::pipeline::channel::Sender<Option<super::startup::CheckReply>>>,
    stop: OnceLock<()>,
    #[cfg(feature = "dev-log")]
    pub(super) stop_request: OnceLock<(&'static str, Option<crate::protocol::QpcTick>)>,
    pub(super) environment: Arc<EnvironmentSignals>,
    pub(super) controller_progress: ControllerProgress,
    pub(super) hotkey_keys: [u16; 4],
    pub(super) repair_epochs: OnceLock<super::super::pipeline::channel::Sender<super::super::live_repair::Epoch>>,
    pub(super) frames_opening: OnceLock<FramesOpening>,
}

/// Only the selector consumes controller heartbeat samples. This is not
/// the attempt time origin and never substitutes for the selector's QPC.
pub(super) struct ControllerProgress(pub(super) concurrent_queue::ConcurrentQueue<crate::protocol::QpcTick>);
impl Default for ControllerProgress {
    fn default() -> Self { Self(concurrent_queue::ConcurrentQueue::bounded(1)) }
}

impl Lifecycle {
    pub(super) fn for_controller(hotkey_keys: [u16; 4], facts: &Facts, monitors: impl Iterator<Item = crate::protocol::MonitorId>) -> Self {
        Self {
            environment: Arc::new(EnvironmentSignals {
                power: super::environment::PowerChannels::new(monitors), ..Default::default()
            }),
            hotkey_keys, first_attempt: facts.first_attempt.clone(),
            origin: facts.bounds.origin.clone(), ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn new(hotkey_keys: [u16; 4]) -> Self {
        let facts = Facts::default();
        let mut lifecycle = Self::for_controller(hotkey_keys, &facts, std::iter::once(crate::protocol::MonitorId(1)));
        lifecycle.facts = Mutex::new(facts);
        lifecycle
    }

    pub(super) fn publish_correction_limits(&self, facts: &Facts) {
        use crate::session::SessionPhase::{Recording, Paused, Stopping};
        let limits = (!facts.clock.failed && matches!(facts.status.phase, Recording | Paused | Stopping))
            .then(|| super::PackageLimits::from_facts(facts));
        for inbox in &self.corrections { let _ = inbox.limits.force_push(limits.clone()); }
        self.pipeline_notify().correction_changed();
    }

    pub(super) fn pipeline_notify(&self) -> super::super::pipeline::Notify {
        self.pipeline.get().map_or_else(Default::default, |pipeline| pipeline.notifier())
    }

    #[cfg(test)]
    pub(super) fn lock(&self) -> MutexGuard<'_, Facts> {
        self.facts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn stop_requested(&self) -> bool {
        self.stop.get().is_some()
    }

    /// The Windows session is ending.
    pub(super) fn session_ending(&self) -> bool {
        self.environment.session_end.get().is_some()
    }

    /// Stop was requested or the Windows session is ending.
    pub(super) fn closing(&self) -> bool {
        self.stop_requested() || self.session_ending()
    }

    /// Cancel startup verification without waiting for the input owner.
    pub(super) fn close_startup_checks(&self) {
        if let Some(requests) = self.startup_checks.get() { requests.close(); }
    }

    /// Latch Stop. True when this call set the latch first.
    pub(super) fn latch_stop(&self, _reason: &'static str) -> bool {
        if self.stop.set(()).is_err() { return false; }
        #[cfg(feature = "dev-log")]
        let _ = self.stop_request.set((_reason, clock::qpc().ok()));
        self.close_startup_checks();
        self.pipeline_notify().publish(super::super::pipeline::Event::Control);
        true
    }

    pub(super) fn session_end_stop_deadline(&self) -> Option<Instant> {
        self.environment.session_end.get().map(|end| end.started + SESSION_END_CONTROLLER_BUDGET)
    }

    pub(super) fn session_end_segment_deadline(&self) -> Option<Instant> {
        self.environment.session_end.get().map(|end| end.started + SUSPEND_BUDGET)
    }

    pub(super) fn apply_session_end_deadlines(&self, facts: &mut Facts) {
        if let Some(end) = self.environment.session_end.get() {
            let started = end.started;
            keep_earlier(&mut facts.stop_deadline, started + SESSION_END_CONTROLLER_BUDGET);
            keep_earlier(&mut facts.session_end_deadline, started + SESSION_END_CONTROLLER_BUDGET);
            keep_earlier(&mut facts.segment_deadline, started + SUSPEND_BUDGET);
        }
    }
}

pub(super) fn request_stop(
    lifecycle: &Lifecycle, wake: &screen_fix_native_observation::wake::WakeEvent, reason: &'static str,
) -> Result<(), CommandError> {
    lifecycle.latch_stop(reason);
    // A failed signal does not undo the latched Stop.
    wake.set().map_err(|_| CommandError::ControllerUnavailable)
}

pub(crate) struct Control {
    pub(super) fixture_openings: RefCell<super::super::pipeline::channel::Receiver<FixtureOpening>>,
    pub(super) opening: Cell<FixtureOpening>,
    pub(super) next_save: Cell<u64>,
    pub(super) lifecycle: Arc<Lifecycle>,
    pub(super) commands: super::super::pipeline::channel::Sender<SessionCommand>,
    pub(super) wake: Arc<screen_fix_native_observation::wake::WakeEvent>,
}

impl Control {
    pub(crate) fn stop_for_indicator_failure(&self) {
        let _ = request_stop(&self.lifecycle, &self.wake, "indicator failure");
    }

    pub(crate) fn confirm_fixture_save(
        &self, signal: FixtureSave,
    ) -> Result<Receiver<FixtureSaveResult>, FixtureSaveError> {
        let qpc = clock::qpc().map_err(|_| FixtureSaveError::ClockUnavailable)?;
        if let Ok(opening) = self.fixture_openings.borrow_mut().try_recv() {
            self.opening.set(opening);
        }
        let boundary = self.opening.get().filter(|_| !self.lifecycle.closing()).ok_or(FixtureSaveError::AdmissionClosed)?;
        let origin = self.lifecycle.origin.get().copied().ok_or(FixtureSaveError::ClockUnavailable)?;
        if qpc < boundary.qpc { return Err(FixtureSaveError::ClockUnavailable); }
        let next = self.next_save.get().checked_add(1).ok_or(FixtureSaveError::ControllerUnavailable)?;
        let (reply, result) = mpsc::sync_channel(1);
        let receipt = Receipt { qpc, clock: origin, boundary, tick_anchor: None };
        let notice = FixtureNotice { signal, id: SaveId(next), receipt, reply: Some(reply) };
        self.lifecycle.fixture_saves.0.push(notice).map_err(|error| match error {
            concurrent_queue::PushError::Full(_) => FixtureSaveError::Busy,
            concurrent_queue::PushError::Closed(_) => FixtureSaveError::AdmissionClosed,
        })?;
        self.next_save.set(next);
        self.lifecycle.pipeline_notify().wake_buffer();
        Ok(result)
    }

    pub(crate) fn submit(&self, command: SessionCommand) -> Result<(), CommandError> {
        if command == SessionCommand::Stop {
            return request_stop(&self.lifecycle, &self.wake, "user stop command");
        }
        if !matches!(command, SessionCommand::Pause(PauseReason::User) | SessionCommand::Resume(PauseReason::User)) {
            return Err(CommandError::PauseUnavailable);
        }
        if matches!(self.commands.send_counted(command, |_| ()), super::super::pipeline::channel::Delivery::Closed) {
            return Err(CommandError::ControllerUnavailable);
        }
        self.wake.set().map_err(|_| CommandError::ControllerUnavailable)
    }
}

#[cfg(test)]
#[test]
fn controller_and_workers_share_the_same_start_and_first_failure() {
    let facts = Facts::default();
    let lifecycle = Lifecycle::for_controller([0; 4], &facts, std::iter::empty());
    assert!(Arc::ptr_eq(&facts.bounds.origin, &lifecycle.origin));
    assert!(Arc::ptr_eq(&facts.first_attempt, &lifecycle.first_attempt));
    let _fixture = lifecycle.lock();
    assert!(lifecycle.latch_stop("controller ownership fixture"));
    assert!(!lifecycle.latch_stop("subsequent stop"));
    #[cfg(feature = "dev-log")]
    assert_eq!(lifecycle.stop_request.get().map(|request| request.0), Some("controller ownership fixture"));
    assert!(lifecycle.stop_requested());
}
