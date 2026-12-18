mod elevated_lane;
mod gate;
mod provisional;
mod receiver;
mod resync;
pub(crate) use resync::on_input_desktop;
mod rows;
mod saves;
mod text;
mod writer;

use std::{
    collections::BTreeMap,
    ops::ControlFlow,
    time::{Duration, Instant},
};

use serde_json::json;

use crate::{
    capture::input::HeldBoundary,
    package::{journal::JournalIngress, metadata::{AttemptLayout, InputBlindReason, InputCapture, InputPublication, InputTailReason, SourceBlindReason, UncertifiedInputTail}, outcome::SuppressionClass},
    capture::save::{FixtureSaveError, SaveWindowContext},
    protocol::{MonitorId, QpcTick, RequestId, SessionId, SessionTimeUs, ipc::{ConfigureInput, HelperToCore, InputRegistration, elevated::runtime::CoverageReason}},
    platform::windows::controller::{Admission, ControlInbox, ControlPrefix, PauseProducer, PausedVideo, Receipt, WorkerSession},
    session::{AdmissionBoundary, PauseReason, hotkey::ControlOutcome, labels::{input_tail_reason, pen_capture}},
};

use super::{ProbeError, RecordingReport, clock, context::{Context, FramePolicy}, display::topology::BufferTopology, elevated::{InputStagingLoss, Selector}, input_helper::{HelperError, InputHelper, READY_WAIT}, still_rows, stills, unavailable};
use crate::devlog::devlog;
use elevated_lane::drain_elevated_prefix;
use rows::{blind_pause_rows, discontinuity_row, pause_row, paused_slot_ranges, resume_row, staging_loss_row};
use saves::{ElevatedSaves, route_fixture};
use writer::{ContextWriter, InputTiming, InputWriter};

/// The bounded wait for producer progress past a pause cutoff (§6.3).
const PAUSE_CERTIFICATION_WAIT: Duration = Duration::from_millis(250);
/// Stop-budget share kept for helper cleanup, journal close and manifest
/// publication after the closing certification wait.
const STOP_FINALIZATION_RESERVE: Duration = Duration::from_secs(2);
/// The step of a bounded wait at a pause or stop boundary.
const BOUNDARY_WAIT_STEP: Duration = Duration::from_millis(2);
/// The service period of the helper and the context while paused.
const PAUSED_SERVICE_STEP: Duration = Duration::from_millis(5);

fn reserve_finalization(stop: Instant) -> Instant {
    stop.checked_sub(STOP_FINALIZATION_RESERVE).unwrap_or(stop)
}

// Stop can overtake the environment notification carrying the suspend limit.
fn collector_stop_limit(limits: super::pipeline::DrainLimits) -> Option<Instant> {
    limits.stop.into_iter().chain(limits.forced).min()
}

/// Only tighten the original wait, even if it used the no-Stop fallback.
pub(super) fn certification_until(
    session: &WorkerSession, limits: super::pipeline::DrainLimits, until: Instant,
) -> Instant {
    session.capture_drain_limits(limits).stop.map_or(until, |stop| until.min(reserve_finalization(stop)))
}

pub(super) struct Session {
    layout: AttemptLayout,
    foreground: super::context::ForegroundInbox,
    input: JournalIngress,
    context: JournalIngress,
    worker: StopOnExit,
    boundaries: super::pipeline::InputPrefix,
    controls: ControlInbox,
    topology: BufferTopology,
    cursor_port: super::context::cursor::Port,
    still_endpoints: BTreeMap<MonitorId, stills::Requests>,
    still_rows: still_rows::Rows,
    reports: Option<super::pipeline::channel::Sender<RecordingReport>>,
    executable_versions: super::context::ExecutableVersions,
    result: std::sync::mpsc::SyncSender<(Result<InputPrefix, ProbeError>, Option<super::input_helper::HelperExit>)>,
}

// Local to the CPU loop. A suspend limit can arrive or be cleared while
// the same pause is still draining, without a new capture boundary.
#[derive(Default)]
pub(super) struct ServiceTiming {
    pub wait: std::cell::Cell<Duration>,
    pub pause: std::cell::Cell<super::pipeline::DrainLimits>,
}

impl Session {
    pub(super) async fn run(mut self, policy: std::rc::Rc<FramePolicy>, step: std::rc::Rc<ServiceTiming>) {
        let env = PumpEnv { layout: &self.layout, frame_policy: &policy, session: &self.worker.0,
            topology: &self.topology, still_endpoints: &self.still_endpoints, still_rows: &self.still_rows,
            reports: self.reports.as_ref() };
        let session = env.session;
        let mut child_exit = None;
        let result = async {
            if self.boundaries.stopped()? { return Ok(InputPrefix::cancelled()); }
            let session_id = SessionId::new(self.layout.id().as_str())
                .map_err(|_| unavailable("The input helper session identity is invalid"))?;
            let frequency = clock::frequency()?;
            let (exit, mut helper) = InputHelper::start(ConfigureInput {
                session: session_id.clone(),
                attempt: self.layout.id().clone(),
                qpc_frequency: frequency,
                pen_hid: session.config().profile().pen_hid(),
            }, &session.buffer_endpoint()?.wake)?;
            child_exit = Some(exit);
            session.update_standard_evidence(|evidence| evidence.launched = true);
            devlog!("input", "standard helper started pen_hid={}", session.config().profile().pen_hid());
            let launched = Instant::now();
            let Some(registration) = await_registration(&mut helper, session, &mut self.boundaries, &step.wait).await? else {
                devlog!("input", "standard helper shut down before readiness: the session closed");
                return Ok(InputPrefix::cancelled());
            };
            let required_ready = registration.required_ready()
                && (!session.config().profile().pen_hid() || registration.pen_hid);
            devlog!("input", "standard helper ready wait_ms={} required_ready={required_ready} registration={registration:?}",
                launched.elapsed().as_millis());
            let checks = session.connect_startup_checks()?;
            session.input_ready(registration, required_ready);
            session.update_standard_evidence(|evidence| {
                evidence.registration_reported = true;
                evidence.required_registration_ready = required_ready;
            });
            if !required_ready {
                return Err(unavailable("The input helper did not confirm all required input registrations"));
            }
            let _apartment = super::com_apartment()?;
            pump(env, self.boundaries, self.controls, checks, self.input, self.context, self.executable_versions,
                self.foreground, self.cursor_port, helper, registration, session_id, frequency, &step).await
        }.await;
        let _ = self.result.send((result, child_exit));
    }
}

/// Return to the Windows message and CPU download loop. Queue publication can
/// wake the owner before the next existing input service deadline.
pub(super) async fn service_again(wait: &std::cell::Cell<Duration>, delay: Duration) {
    let mut yielded = false;
    std::future::poll_fn(|_| {
        if yielded { return std::task::Poll::Ready(()); }
        yielded = true;
        wait.set(delay);
        std::task::Poll::Pending
    }).await
}

pub(super) fn with_journal(
    buffer: &super::pipeline::channel::Sender<Session>, controls: ControlInbox, layout: &AttemptLayout,
    foreground: super::context::ForegroundInbox, input: JournalIngress,
    context: JournalIngress, session: &WorkerSession, topology: BufferTopology, cursor_port: super::context::cursor::Port,
    still_endpoints: BTreeMap<MonitorId, stills::Requests>, still_rows: still_rows::Rows,
    reports: Option<super::pipeline::channel::Sender<RecordingReport>>,
    executable_versions: super::context::ExecutableVersions,
) -> Result<InputPrefix, ProbeError> {
    let stop = StopOnExit(session.clone());
    let mut boundaries = session.pipeline_notify().connect_buffer_boundaries()
        .ok_or_else(|| unavailable("Connect the admission input"))?;
    if boundaries.stopped()? { return Ok(InputPrefix::cancelled()); }
    let (result, completed) = std::sync::mpsc::sync_channel(1);
    let request = Session { layout: layout.clone(), foreground, input,
        context, worker: stop, boundaries, controls, topology, cursor_port, still_endpoints, still_rows, reports,
        executable_versions, result };
    if buffer.send_or_return(request, |_| ()).is_err() {
        return Err(unavailable("The CPU buffer did not accept the input session"));
    }
    let (prefix, child_exit) = completed.recv().map_err(|_| unavailable("The CPU buffer ended before input finalization"))?;
    drop(child_exit);
    prefix
}

struct StopOnExit(WorkerSession);

impl Drop for StopOnExit {
    fn drop(&mut self) {
        self.0.request_stop();
        self.0.close_fixture_saves();
    }
}

pub(super) struct InputPrefix {
    pub(super) cutoff: Option<AdmissionBoundary>,
    pub(super) capture: Option<InputCapture>,

}

impl InputPrefix {
    pub(super) fn cancelled() -> Self {
        Self {
            cutoff: None,
            capture: None,
        }
    }
}

async fn pump(
    env: PumpEnv<'_>, boundaries: super::pipeline::InputPrefix, controls: ControlInbox,
    checks: super::pipeline::channel::Receiver<Option<super::controller::CheckReply>>,
    input: JournalIngress,
    context: JournalIngress,
    executable_versions: super::context::ExecutableVersions,
    foreground: super::context::ForegroundInbox, cursor_port: super::context::cursor::Port,
    helper: InputHelper, registration: InputRegistration, session_id: SessionId,
    frequency: crate::protocol::QpcFrequency, step: &ServiceTiming,
) -> Result<InputPrefix, ProbeError> {
    let PumpEnv { layout, frame_policy, session, topology, still_endpoints, still_rows, .. } = env;
    let source = Selector::new(layout.id().clone(), session_id, frequency, session.config(), frame_policy, session)
        .map_err(|_| unavailable("Start foreground source selection"))?;
    let native_context = Context::start(cursor_port, session.config(), topology, executable_versions, foreground)?;
    let input_settings = native_context.input_settings();
    let remote = remote_session();
    let mut video_boundaries = session.pipeline_notify().connect_video_boundaries()
        .ok_or_else(|| unavailable("Connect the video pause boundary input"))?;
    if !session.stop_requested() {
        session.ready().map_err(|error| error.owned_by(super::FailureComponent::Controller))?;
    }
    let receiver = receiver::Receiver::new(session.hotkey_keys(), still_endpoints.clone(), still_rows.clone(),
        input_settings.known_controller_processes.clone().unwrap_or_default());
    let mut pump = Pump {
        power: Default::default(),
        boundaries, controls, checks, launchers: Default::default(), checked_foreground: false, env, elevated_saves: ElevatedSaves::default(), elevated_visit: None,
        receiver,
        native_context, source, helper: HelperSlot { retired: None, active: Some(helper) },
        context: ContextWriter::new(context), input: InputWriter::new(input),
    };
    let yield_to_buffer = |boundaries: &super::pipeline::InputPrefix, delay| {
        step.pause.set(boundaries.received_limits());
        service_again(&step.wait, delay)
    };
    let mut phase = InputPhase::Admitted;
    let (cutoff, paused) = loop {
        match phase {
            InputPhase::Closing(mut boundary) => {
                phase = if pump.service_closing(&mut boundary)? {
                    pump.pause(boundary.poll)?
                } else {
                    yield_to_buffer(&pump.boundaries, BOUNDARY_WAIT_STEP).await;
                    InputPhase::Closing(boundary)
                };
                continue;
            }
            InputPhase::VideoPrefix(mut pending) => {
                let closed = pending.poll.cutoff;
                receive_video_boundaries(&mut video_boundaries, closed, &mut pending.ranges);
                if pending.ranges.len() == session.config().monitors().len() || !pump.boundaries.pending(closed) {
                    phase = pump.finish_pause_row(pending)?;
                } else {
                    pump.tick_paused(pending.poll)?;
                    yield_to_buffer(&pump.boundaries, BOUNDARY_WAIT_STEP).await;
                    phase = InputPhase::VideoPrefix(pending);
                }
                continue;
            }
            InputPhase::Paused(mut state) => {
                if pump.service_pause(&mut state)? {
                    yield_to_buffer(&pump.boundaries, PAUSED_SERVICE_STEP).await;
                    phase = InputPhase::Paused(state);
                } else {
                    if let Some(stopped) = pump.end_pause(state)? {
                        break (Some(stopped.0), Some(stopped));
                    }
                    phase = InputPhase::Admitted;
                }
                continue;
            }
            InputPhase::Admitted => {}
        }
        let cutoff = match pump.admit_once()? {
            ControlFlow::Break(cutoff) => cutoff,
            ControlFlow::Continue(delay) => {
                yield_to_buffer(&pump.boundaries, delay).await;
                continue;
            }
        };
        let Some(closed) = cutoff.filter(|cutoff| pump.boundaries.pending(*cutoff)) else {
            break (cutoff, None);
        };
        phase = InputPhase::Closing(pump.begin_pause(closed)?);
    };
    #[cfg(feature = "dev-log")]
    devlog!("fifo", "input_checks={:?} video_boundaries={:?}", pump.checks.counts(), video_boundaries.counts());
    step.pause.set(pump.boundaries.received_limits());
    pump.stop(cutoff, paused, registration, remote, input_settings, &step.wait).await
}

/// A pause that lasted until Stop: its cutoff, its reasons and the paused
/// video slot ranges.
type PausedAtStop = (AdmissionBoundary, Vec<PauseReason>, Vec<PausedVideo>);

enum InputPhase {
    Admitted,
    Closing(ClosingInput),
    VideoPrefix(PausePrefix),
    Paused(PausedInput),
}

fn receive_video_boundaries(
    incoming: &mut super::pipeline::channel::Receiver<(AdmissionBoundary, PausedVideo)>,
    closed: AdmissionBoundary, ranges: &mut Vec<PausedVideo>,
) {
    while let Ok((cutoff, range)) = incoming.try_recv() {
        // Retain the first position and the monitor order used by all three rows.
        if cutoff == closed && let Err(at) = ranges.binary_search_by_key(&range.monitor, |entry| entry.monitor) {
            ranges.insert(at, range);
        }
    }
}

struct PausePrefix {
    ranges: Vec<PausedVideo>,
    poll: PausedPoll,
    discarded_context: u64,
    controls: ControlPrefix,
    tail: Option<UncertifiedInputTail>,
    resume_chord: bool,
}

struct PausedInput {
    poll: PausedPoll,
    ranges: Vec<PausedVideo>,
    resume_chord: bool,
    discarded_context: u64,
}

struct ClosingInput {
    poll: PausedPoll,
    certify_until: Option<Instant>,
}

/// What every step of the input pump reads and never owns.
#[derive(Clone, Copy)]
struct PumpEnv<'a> {
    layout: &'a AttemptLayout,
    frame_policy: &'a FramePolicy,
    session: &'a WorkerSession,
    topology: &'a BufferTopology,
    still_endpoints: &'a BTreeMap<MonitorId, stills::Requests>,
    still_rows: &'a still_rows::Rows,
    reports: Option<&'a super::pipeline::channel::Sender<RecordingReport>>,
}

impl PumpEnv<'_> {
    /// Fail and cancel the foreground source; its frames are no longer published.
    fn fail_source(self, source: &mut Selector<'_>, context: &mut Context<'_>, failure: screen_fix_elevated::Failure) {
        context.discard_elevated_clipboard(None);
        self.frame_policy.clear();
        self.session.fail_source(source.stage(), failure);
        source.cancel();
    }
}

/// The standard input helper, and the last one retired after a failure.
/// Fields drop in this order: the retired helper before the active one.
struct HelperSlot {
    retired: Option<InputHelper>,
    active: Option<InputHelper>,
}

impl HelperSlot {
    fn is_live(&self) -> bool {
        self.active.is_some()
    }

    /// Retire the active helper; it is kept until the pump ends.
    fn retire(&mut self) {
        if let Some(mut helper) = self.active.take() {
            helper.retire();
            self.retired = Some(helper);
        }
    }

    /// Hand the active helper the environment changes, then consume its
    /// records. Nothing without an active helper.
    fn poll_with_env(&mut self, session: &WorkerSession, consume: impl FnMut(HelperToCore)) -> Result<(), HelperError> {
        self.poll_if(session, || true, consume)
    }

    fn poll_if(&mut self, session: &WorkerSession, dispatch: impl FnOnce() -> bool,
        consume: impl FnMut(HelperToCore)) -> Result<(), HelperError> {
        let Some(child) = &mut self.active else { return Ok(()) };
        child.notify(session.take_input_environment()).and_then(|()| child.poll(dispatch, consume))
    }

    /// Poll the helper at a closing boundary. Records are accepted up to the
    /// cutoff while `admitted`; otherwise only the device inventory is kept.
    /// A failure retires the helper.
    fn poll_paused(
        &mut self, receiver: &mut receiver::Receiver, native: &mut Context<'_>, env: PumpEnv<'_>, poll: PausedPoll,
        boundaries: &mut super::pipeline::InputPrefix,
    ) -> Result<(), ProbeError> {
        let session = env.session;
        let mut accepted = Ok(());
        // The helper may have delivered the first resumed record while we
        // were polling. Leave the published prefix in IPC if Resume arrived.
        let result = self.poll_if(session, || poll.admitted || boundaries.pending(poll.cutoff), |record| {
            if poll.admitted {
                keep_first_error(&mut accepted, || receiver.accept_closing(record, poll.receipt, poll.cutoff, poll.retired, native));
            } else {
                receiver.collect_ordinary_inventory(record, poll.ordinary);
            }
        });
        accepted?;
        if let Err(error) = result {
            let at = clock::qpc().ok().and_then(|now| poll.receipt.clock.time(now).ok())
                .unwrap_or(poll.cutoff.time);
            if poll.ordinary {
                // Once the pause prefix is published, the input stream holds no
                // runtime health row; the activity loss keeps its final row.
                note_helper_failure(session, env.reports, receiver, error, at, poll.admitted);
            } else {
                note_inactive_helper_failure(session, error, at);
            }
            self.retire();
        }
        Ok(())
    }
}

/// How the helper is polled while a closing boundary waits.
#[derive(Clone, Copy)]
struct PausedPoll {
    receipt: Receipt,
    cutoff: AdmissionBoundary,
    /// Records before the cutoff are still admitted.
    admitted: bool,
    /// An ordinary source change already excluded new input for this opening.
    retired: bool,
    /// The closing epoch is ordinary.
    ordinary: bool,
}

/// The input lane of an open admission interval.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// The elevated source owns the epoch.
    Elevated,
    /// The standard helper's input is admitted.
    OrdinaryLive,
    /// After the source-change latch: standard input is counted, not admitted (E1).
    Latched,
    /// Standard input is not admitted; only the device inventory is kept.
    Inactive,
}

impl Lane {
    fn select(elevated: bool, source: &Selector<'_>, boundaries: &mut super::pipeline::InputPrefix, receipt: Receipt) -> Self {
        if elevated {
            return Self::Elevated;
        }
        let epoch = receipt.boundary.epoch;
        Self::ordinary(epoch, source.retired_ordinary, source.ordinary_allowed()
            && source.source_active(boundaries, epoch, false))
    }

    fn ordinary(epoch: crate::protocol::AdmissionEpoch,
        retired: Option<crate::protocol::AdmissionEpoch>, allowed: bool) -> Self {
        if retired == Some(epoch) { return Self::Latched; }
        if allowed { Self::OrdinaryLive } else { Self::Inactive }
    }

    fn closing_packet(retired: bool, at: QpcTick, cutoff: AdmissionBoundary) -> Self {
        if at >= cutoff.qpc { Self::Inactive }
        else if retired { Self::Latched }
        else { Self::OrdinaryLive }
    }
}

/// How Stop closes the input prefix, decided once at its cutoff. Each
/// closed variant carries the foreground closing receipt of its cutoff.
enum Closing {
    /// No admitted epoch closed.
    NoAdmission,
    /// A pause lasted until Stop: the input prefix closed at the pause cutoff.
    WhilePaused { cutoff: AdmissionBoundary, receipt: Receipt, elevated: bool, reasons: Vec<PauseReason>, ranges: Vec<PausedVideo> },
    /// Stop closed an ordinary epoch.
    Ordinary { cutoff: AdmissionBoundary, receipt: Receipt },
    /// Stop closed an elevated epoch.
    Elevated { cutoff: AdmissionBoundary, receipt: Receipt },
}

impl Closing {
    fn new(boundaries: &mut super::pipeline::InputPrefix, cutoff: Option<AdmissionBoundary>, paused: Option<PausedAtStop>) -> Result<Self, ProbeError> {
        let Some(cutoff) = cutoff else { return Ok(Self::NoAdmission) };
        let receipt = boundaries.closing_receipt(cutoff)?;
        let elevated = boundaries.source_opening(receipt.boundary)?.elevated;
        Ok(match paused {
            Some((_, reasons, ranges)) => Self::WhilePaused { cutoff, receipt, elevated, reasons, ranges },
            None if elevated => Self::Elevated { cutoff, receipt },
            None => Self::Ordinary { cutoff, receipt },
        })
    }

    /// The closed cutoff and its receipt.
    fn closed(&self) -> Option<(AdmissionBoundary, Receipt)> {
        match self {
            Self::NoAdmission => None,
            Self::WhilePaused { cutoff, receipt, .. } | Self::Ordinary { cutoff, receipt } | Self::Elevated { cutoff, receipt } =>
                Some((*cutoff, *receipt)),
        }
    }

    /// The cutoff and receipt of an interval Stop closes while it is open.
    fn open(&self) -> Option<(AdmissionBoundary, Receipt)> {
        match self {
            Self::Ordinary { cutoff, receipt } | Self::Elevated { cutoff, receipt } => Some((*cutoff, *receipt)),
            Self::NoAdmission | Self::WhilePaused { .. } => None,
        }
    }

    /// The cutoff and receipt of an ordinary interval Stop closes; Stop then
    /// decides its prefix from the helper's own drain.
    fn ordinary(&self) -> Option<(AdmissionBoundary, Receipt)> {
        match self {
            Self::Ordinary { cutoff, receipt } => Some((*cutoff, *receipt)),
            _ => None,
        }
    }
}

/// The input pump's state across admission intervals. Fields drop in the
/// order the pump's locals did; each writer drops its pending flush outcome
/// with its ingress, after the helpers.
struct Pump<'a> {
    power: super::controller::PowerState,
    boundaries: super::pipeline::InputPrefix,
    controls: ControlInbox,
    checks: super::pipeline::channel::Receiver<Option<super::controller::CheckReply>>,
    launchers: super::preflight::LauncherCache,
    checked_foreground: bool,
    env: PumpEnv<'a>,
    elevated_saves: ElevatedSaves,
    /// The elevated visit the receiver and context currently apply.
    elevated_visit: Option<crate::protocol::ipc::elevated::VisitBinding>,
    receiver: receiver::Receiver,
    native_context: Context<'a>,
    source: Selector<'a>,
    helper: HelperSlot,
    context: ContextWriter,
    input: InputWriter,
}

impl Pump<'_> {
    fn tick_source(&mut self, active: Option<super::pipeline::InputOpening>) {
        let ordinary = self.helper.is_live().then(|| self.receiver.helper_checked());
        let changes = self.env.session.take_elevated_environment();
        if let Err(failure) = self.source.tick(self.env.topology, active, changes, ordinary, &mut self.boundaries, &mut self.native_context) {
            self.env.fail_source(&mut self.source, &mut self.native_context, failure);
        }
    }

    /// One poll of the admission state: `Break` with the closing cutoff once
    /// admission closed.
    fn admit_once(&mut self) -> Result<ControlFlow<Option<AdmissionBoundary>, Duration>, ProbeError> {
        let session = self.env.session;
        let observed_at = clock::qpc()?;
        let admission = self.boundaries.admission(observed_at);
        if self.env.frame_policy.origin().is_none() && let Some(clock) = self.boundaries.origin() {
            self.env.frame_policy.bind_origin(clock);
        }
        let receipt = match admission? {
            Admission::Closed(cutoff) => return Ok(ControlFlow::Break(cutoff)),
            _ if session.closing() => return Ok(ControlFlow::Continue(PAUSED_SERVICE_STEP)),
            Admission::Starting => {
                // Startup checks can receive Start during this very poll.
                // Bind before yielding the loop to any further WinEvent callbacks.
                let result = self.service_starting(observed_at);
                if let Some(clock) = self.boundaries.origin() {
                    self.env.frame_policy.bind_origin(clock);
                }
                result?;
                return Ok(ControlFlow::Continue(PAUSED_SERVICE_STEP));
            }
            Admission::Open(receipt) => receipt,
        };
        if observed_at < receipt.boundary.qpc {
            return Ok(ControlFlow::Continue(PAUSED_SERVICE_STEP));
        }
        let opening = self.boundaries.source_opening(receipt.boundary)?;
        self.tick_source(Some(opening));
        let lane = Lane::select(opening.elevated, &self.source, &mut self.boundaries, receipt);
        // A Pause or Stop during source service belongs to the closing drain.
        // Consume it before an inactive poll can discard the ordinary tail.
        let observed_at = clock::qpc()?;
        let receipt = match self.boundaries.after_source_service(receipt, observed_at)? {
            ControlFlow::Continue(current) => current,
            ControlFlow::Break(cutoff) => return Ok(ControlFlow::Break(cutoff)),
        };
        // A Stop latch or Windows session end can precede the controller's
        // sampled cutoff. Leave the helper queue for the closing-prefix poll.
        if session.closing() { return Ok(ControlFlow::Continue(PAUSED_SERVICE_STEP)); }
        if lane != Lane::OrdinaryLive {
            self.drain_inactive_helper(lane, receipt)?;
        }
        if lane == Lane::OrdinaryLive && let Some(timing) = ContextWriter::timing(receipt, observed_at)? {
            for event in self.native_context.poll(receipt, observed_at, self.env.frame_policy,
                |epoch| self.source.source_active(&mut self.boundaries, epoch, false))? {
                self.context.event(event, timing)?;
            }
        }
        self.cleanup_journals(receipt, observed_at)?;
        // The focused window's placement, from this poll's or an elevated read's bounds.
        if let Some(unselected) = self.native_context.take_unselected_change() {
            session.focused_window_unselected(unselected);
        }
        for notice in session.take_fixture_saves() {
            if lane == Lane::Elevated {
                self.elevated_saves.fixture(notice);
            } else {
                let result = if lane == Lane::OrdinaryLive {
                    route_fixture(&notice, self.env, &mut self.native_context, receipt, None)
                } else {
                    Err(FixtureSaveError::UnapprovedContext)
                };
                notice.finish(result);
            }
        }
        let controls = self.controls.take();
        let wrote_control = !controls.records.is_empty();
        self.receiver.accept_controls(&controls, receipt, false)?;
        match lane {
            Lane::Elevated => self.service_elevated(receipt, observed_at)?,
            Lane::OrdinaryLive if self.helper.is_live() => self.service_ordinary(receipt)?,
            Lane::OrdinaryLive | Lane::Latched | Lane::Inactive => {}
        }
        self.publish_tick(lane, receipt, observed_at, controls, wrote_control)?;
        // The helper signals this owner on publication, including progress.
        // Keep the existing stall deadline as a backstop if it dies silently.
        let delay = if lane == Lane::OrdinaryLive && self.helper.is_live() {
            receiver::STALL_BLIND
        } else { PAUSED_SERVICE_STEP };
        Ok(ControlFlow::Continue(delay))
    }

    /// Before admission opens: the countdown keeps startup modifiers, and
    /// while a source switch is prepared only the device inventory is kept.
    fn service_starting(&mut self, observed_at: QpcTick) -> Result<(), ProbeError> {
        let session = self.env.session;
        // A foreground reply or a ready source can let the controller open
        // Start immediately. Finish countdown-only intake before either one.
        self.native_context.discard_countdown_notifications(observed_at);
        if self.helper.is_live() {
            if self.source.switching() || !self.source.ordinary_allowed() || self.boundaries.source_preparation().is_some() {
                if let Err(error) = self.helper.poll_if(session, || self.boundaries.starting(),
                    |record| self.receiver.collect_ordinary_inventory(record, false)) {
                    note_inactive_helper_failure(session, error, SessionTimeUs(0));
                    self.helper.retire();
                }
            } else {
                self.helper.poll_if(session, || self.boundaries.starting(), |record| self.receiver.countdown(record))?;
            }
        }
        // A previous readiness reply can open Start during this poll.
        // Leave the retained batch and source selection to the next admission.
        if !self.boundaries.starting() { return Ok(()); }
        self.tick_source(None);
        session.verify_startup(&mut self.checks, || {
            let config = session.config();
            if std::mem::replace(&mut self.checked_foreground, true)
                && let pending @ super::preflight::ForegroundCheck::NotApproved(..) =
                    super::preflight::validate_foreground(config, &mut self.launchers)?
            {
                return Ok(pending);
            }
            session.window_coverage(super::preflight::window_coverage(config));
            super::preflight::validate_foreground(config, &mut self.launchers)
        });
        Ok(())
    }

    /// Drain the standard helper outside an ordinary interval: after the
    /// source-change latch its input is counted, otherwise only the device
    /// inventory is kept.
    fn drain_inactive_helper(&mut self, lane: Lane, receipt: Receipt) -> Result<(), ProbeError> {
        let session = self.env.session;
        let mut drained = Ok(());
        let polled = self.helper.poll_with_env(session, |record| if lane == Lane::Latched {
            keep_first_error(&mut drained, || self.receiver.drain_after_latch(record, receipt));
        } else {
            self.receiver.collect_ordinary_inventory(record, lane != Lane::Elevated);
        });
        if let Err(error) = polled {
            let at = receipt.clock.time(receipt.qpc)?;
            note_inactive_helper_failure(session, error, at);
            self.helper.retire();
        }
        drained?;
        if lane != Lane::Elevated {
            self.env.frame_policy.clear();
        }
        Ok(())
    }

    /// Admit the standard helper's records of an ordinary interval and check
    /// producer liveness; a failure retires the helper.
    fn service_ordinary(&mut self, receipt: Receipt) -> Result<(), ProbeError> {
        let session = self.env.session;
        // Read before the records so progress carries a suspend count no
        // older than its own receipt (S0 marks).
        let power = session.power().input.receive(&mut self.power);
        self.receiver.note_suspends(power.sequence);
        let mut accepted = Ok(());
        let polled = self.helper.poll_with_env(session, |record| {
            keep_first_error(&mut accepted, || self.receiver.accept(record, receipt, None, &mut self.native_context));
        });
        accepted?;
        let at = receipt.clock.time(receipt.qpc)?;
        self.receiver.advance(at);
        for producer in self.receiver.take_hook_reports() {
            note_helper_failure(session, self.env.reports, &mut self.receiver, HelperError::SuspectedHookLoss(producer), at, true);
        }
        let stalled = self.receiver.check_stall(receipt, power)?;
        let failure = polled.err().or_else(|| stalled.map(HelperError::ProducerStalled));
        if let Some(error) = failure {
            note_helper_failure(session, self.env.reports, &mut self.receiver, error, at, true);
            self.helper.retire();
            self.receiver.interrupt(at, HeldBoundary::AdmissionClosed);
        } else {
            self.receiver.try_synchronize(receipt, at, &self.native_context)?;
        }
        Ok(())
    }

    /// The controls, deferred Saves, runtime health, ordinary input and
    /// journal flushes of one poll of an open interval.
    fn publish_tick(
        &mut self, lane: Lane, receipt: Receipt, observed_at: QpcTick, controls: ControlPrefix, wrote_control: bool,
    ) -> Result<(), ProbeError> {
        let session = self.env.session;
        let epoch = receipt.boundary.epoch;
        let certified = self.source.open_visit().filter(|opened| opened.binding.epoch == epoch
            && self.source.current_visit() && self.source.source_active(&mut self.boundaries, epoch, true))
            .and_then(|opened| self.source.certified_before().map(|before| (opened.binding, before)));
        let checkpoint = |id, at| match lane {
            Lane::Elevated => {
                let selected = certified.filter(|(_, before)| at < *before
                    && self.source.source_active(&mut self.boundaries, epoch, true) && self.source.current_visit())
                    .and_then(|(binding, _)| self.native_context.checkpoint_context(at, Some(binding)));
                if selected.is_none() {
                    self.elevated_saves.checkpoint(id, at);
                }
                selected
            }
            Lane::OrdinaryLive if self.source.source_active(&mut self.boundaries, epoch, false) => self.native_context.checkpoint_context(at, None),
            _ => None,
        };
        publish_controls(controls, receipt, observed_at, &mut self.context, checkpoint)?;
        if lane == Lane::Elevated {
            // Outcomes already consumed by Input must reach Context before Stop cuts off live work.
            if session.stop_requested() { return Ok(()); }
            let certified = certified.filter(|_| self.source.source_active(&mut self.boundaries, epoch, true) && self.source.current_visit());
            self.elevated_saves.poll(certified, receipt, observed_at, self.env, &mut self.native_context, &mut self.context, false)?;
            if let Some((_, before)) = certified {
                self.receiver.advance_stills(receipt.clock.time(before)?, true);
            }
        }
        let watermark = receipt.clock.time(observed_at)?;
        if lane == Lane::OrdinaryLive {
            self.publish_ordinary(receipt, observed_at, watermark)?;
        }
        publish_context_health(&mut self.native_context, &mut self.context, session, receipt, observed_at)?;
        self.context.offer_gap(watermark)?;
        self.context.flush(watermark, wrote_control)
    }

    /// Publish the ordinary input prefix through `watermark`, with its source
    /// coverage, pointer rest, still progress and clipboard rows.
    fn publish_ordinary(&mut self, receipt: Receipt, observed_at: QpcTick, watermark: SessionTimeUs) -> Result<(), ProbeError> {
        self.stage_confirmed_text(receipt, observed_at);
        self.receiver.publish(&mut self.native_context, &mut self.input, receipt, watermark, false)?;
        if self.helper.is_live() && let Some(synchronized) = self.receiver.synchronization_qpc()
            && let Some(before) = self.receiver.unresolved_before()
        {
            let start = receipt.clock.time(synchronized.max(receipt.boundary.qpc))?;
            self.env.session.ordinary_coverage(receipt.boundary.epoch, start, before.min(watermark));
        }
        self.receiver.poll_pointer_rest(&mut self.native_context, receipt, observed_at)?;
        self.receiver.advance_stills(watermark, self.helper.is_live());
        if let Some(timing) = ContextWriter::timing(receipt, observed_at)? {
            for event in self.native_context.poll_clipboard(receipt, observed_at) {
                self.context.event(event, timing)?;
            }
        }
        Ok(())
    }

    /// Stage the confirmed text commits observed through `observed_at`, and
    /// the commits lost before confirmation.
    fn stage_confirmed_text(&mut self, receipt: Receipt, observed_at: QpcTick) {
        let (texts, losses) = self.native_context.take_confirmed_text(receipt, observed_at);
        for text in texts {
            self.receiver.stage_confirmed(text, receipt);
        }
        for loss in losses {
            self.receiver.note_loss(loss);
        }
    }

    // A displaced cleanup request cannot lose a revocation. Each snapshot
    // includes prior cuts and Stop carries the complete set in the reserved tail.
    fn cleanup_journals(&mut self, receipt: Receipt, at: QpcTick) -> Result<(), ProbeError> {
        self.input.cleanup(receipt.clock.time(at)?, &mut self.context, || {
            let mut cuts = self.source.coverage.input_cuts(receipt.clock)?;
            cuts.extend_from_slice(&self.native_context.input_cuts);
            Ok(cuts)
        })
    }

    /// Advance source selection, then poll the helper, while a boundary waits.
    fn tick_paused(&mut self, poll: PausedPoll) -> Result<(), ProbeError> {
        self.tick_source(None);
        self.helper.poll_paused(&mut self.receiver, &mut self.native_context, self.env, poll, &mut self.boundaries)
    }

    fn begin_pause(&mut self, closed: AdmissionBoundary) -> Result<ClosingInput, ProbeError> {
        let session = self.env.session;
        self.env.frame_policy.clear();
        self.native_context.discard_elevated_clipboard(None);
        if let Err(failure) = self.source.close(closed.qpc) {
            session.fail_source(self.source.stage(), failure);
            self.source.cancel();
        }
        let receipt = self.boundaries.closing_receipt(closed)?;
        Ok(ClosingInput {
            poll: PausedPoll { receipt, cutoff: closed,
                retired: self.source.retired_ordinary == Some(closed.epoch),
                admitted: true, ordinary: !self.boundaries.source_opening(receipt.boundary)?.elevated },
            certify_until: None,
        })
    }

    fn service_closing(&mut self, boundary: &mut ClosingInput) -> Result<bool, ProbeError> {
        let poll = boundary.poll;
        let session = self.env.session;
        if session.stop_requested() || !self.boundaries.pending(poll.cutoff) { return Ok(true); }
        if !poll.ordinary && boundary.certify_until.is_none() && self.source.awaiting_close() {
            self.tick_source(None);
            return Ok(false);
        }
        let until = *boundary.certify_until.get_or_insert_with(|| Instant::now() + PAUSE_CERTIFICATION_WAIT);
        if Instant::now() >= until { return Ok(true); }
        if !poll.ordinary && !self.source.closing_received(poll.cutoff.qpc) {
            self.tick_source(None);
            return Ok(false);
        }
        if poll.ordinary && self.helper.is_live() && !self.receiver.certified_through(poll.cutoff.time) {
            self.tick_paused(poll)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn pause(&mut self, poll: PausedPoll) -> Result<InputPhase, ProbeError> {
        let env = self.env;
        let session = env.session;
        let PausedPoll { cutoff: closed, receipt, ordinary, .. } = poll;
        let controls = self.controls.take();
        let (certified, saves_certified) = if ordinary {
            (None, None)
        } else {
            elevated_lane::close_context_losses(&mut self.source, &mut self.receiver, &mut self.context, receipt, closed)?;
            self.elevated_saves.closing_checkpoints(&controls);
            let (time, visit) = drain_elevated_prefix(&mut self.source, &mut self.receiver,
                &mut self.native_context, receipt, closed, session)?;
            (Some(time), visit)
        };
        self.elevated_saves.poll(saves_certified, receipt, closed.qpc, env, &mut self.native_context, &mut self.context, true)?;
        let staging_loss = self.source.take_staging_loss();
        if staging_loss.is_some() { self.receiver.note_native_gap(); }
        if !ordinary {
            elevated_lane::note_input_losses(&mut self.source, &mut self.receiver, staging_loss.as_ref(), receipt)?;
        }
        let tail = describe_tail(&self.receiver, &mut self.source, session, receipt, closed, certified);
        let resume_chord = self.receiver.accept_controls(&controls, receipt, false)?;
        if let Some(certified) = certified {
            self.receiver.interrupt_certified(certified, closed.time, HeldBoundary::Pause);
        } else {
            self.receiver.interrupt(closed.time, HeldBoundary::Pause);
        }
        // An uncertified ordinary tail is an explicit blind interval before the
        // pause; with it, the prefix up to the pause is certified (§6.3). Every
        // open input blind interval closes at the cutoff and joins the input
        // prefix published here.
        if let Some(tail) = tail.filter(|tail| tail.reason == Some(InputTailReason::ProducerProgress)) {
            self.receiver.open_blind(InputBlindReason::ProducerStall, tail.first_t_us);
        }
        if ordinary { self.native_context.close_input_visit(receipt, closed.qpc)?; }
        self.receiver.close_blinds(closed.time);
        self.receiver.publish(&mut self.native_context, &mut self.input, receipt, closed.time, true)?;
        session.reject_pending_fixture_saves();
        self.receiver.finish_still_prefix(closed.time, true);
        session.mark_input_prefix(closed);
        let discarded_context = self.native_context.pause(closed.qpc)?;
        let drain = PausedPoll { admitted: false, ..poll };
        self.input.flush_pause(closed.time)?;
        let pending = PausePrefix { ranges: Vec::with_capacity(session.config().monitors().len()), poll: drain, discarded_context, controls, tail, resume_chord };
        self.input.pause();
        let timing = ContextWriter::timing(receipt, closed.qpc)?
            .ok_or_else(|| unavailable("The input pause cutoff is invalid"))?;
        if let Some(loss) = staging_loss {
            publish_staging_loss(&mut self.context, &loss, timing)?;
        }
        self.context.boundaries(self.native_context.close_hung_observation(), timing)?;
        Ok(InputPhase::VideoPrefix(pending))
    }

    fn finish_pause_row(&mut self, pending: PausePrefix) -> Result<InputPhase, ProbeError> {
        let session = self.env.session;
        let PausePrefix { poll, controls, tail, ranges, resume_chord, discarded_context, .. } = pending;
        let PausedPoll { cutoff: closed, receipt, ordinary, .. } = poll;
        let timing = ContextWriter::timing(receipt, closed.qpc)?
            .ok_or_else(|| unavailable("The input pause cutoff is invalid"))?;
        let reasons = self.boundaries.pause_interval_reasons(closed);
        let all_monitors = ranges.len() == session.config().monitors().len();
        let mut pause = pause_row(&reasons, closed.time, tail, &ranges, all_monitors, self.receiver.elevated_hook_loss())
            .map_err(|_| unavailable("Encode a pause row"))?;
        pause["capture_source"] = json!(if ordinary {
            crate::package::metadata::SelectedSourceKind::Ordinary
        } else { crate::package::metadata::SelectedSourceKind::Elevated });
        for event in self.native_context.paused_cursor_rows(closed.qpc, receipt.clock) {
            self.context.event(event, timing)?;
        }
        self.context.boundary(pause, timing)?;
        // Pending context gaps preceded the pause row; later ones follow the resume rows.
        self.context.pause();
        self.context.record_suppressed(SuppressionClass::Pause, discarded_context);
        publish_controls(controls, receipt, closed.qpc, &mut self.context, |_, _| None)?;
        let worker = session.clone();
        self.context.flush_pause(closed.time, move || worker.finish_pause(closed, PauseProducer::Input))?;
        Ok(InputPhase::Paused(PausedInput { poll, ranges, resume_chord,
            discarded_context }))
    }

    fn service_pause(&mut self, paused: &mut PausedInput) -> Result<bool, ProbeError> {
        let env = self.env;
        let session = env.session;
        let PausedPoll { cutoff: closed, receipt, .. } = paused.poll;
        if !self.boundaries.pending(closed) { return Ok(false); }
        if session.closing() { return Ok(true); }
        let at = clock::qpc()?;
        self.helper.poll_paused(&mut self.receiver, &mut self.native_context, env, paused.poll, &mut self.boundaries)?;
        if !self.boundaries.pending(closed) { return Ok(false); }
        self.tick_source(None);
        if !self.boundaries.pending(closed) { return Ok(false); }
        if session.closing() { return Ok(true); }
        self.cleanup_journals(receipt, at)?;
        let discarded = self.native_context.discard_paused_notifications(closed.qpc, at);
        paused.discarded_context = paused.discarded_context.saturating_add(discarded);
        self.context.record_suppressed(SuppressionClass::Pause, discarded);
        if !self.boundaries.pending(closed) { return Ok(false); }
        if session.closing() { return Ok(true); }
        let controls = self.controls.take();
        let wrote_control = !controls.records.is_empty();
        paused.resume_chord |= self.receiver.accept_controls(&controls, receipt, true)?;
        publish_controls(controls, receipt, at, &mut self.context, |_, _| None)?;
        let through = receipt.clock.time(at)?;
        self.context.flush(through, wrote_control)?;
        Ok(true)
    }

    fn end_pause(&mut self, state: PausedInput) -> Result<Option<PausedAtStop>, ProbeError> {
        let PausedInput { poll, ranges, resume_chord, discarded_context, .. } = state;
        let closed = poll.cutoff;
        let opened = self.boundaries.try_reopen(closed, poll.receipt.clock)?.ok_or_else(|| unavailable("The input pause is still active"))?;
        let Some(opened) = opened else {
            // The final location batch is still in flight. Classify it with
            // the rest of the pause after the notification producers exit.
            return Ok(Some((closed, self.boundaries.pause_interval_reasons(closed), ranges)));
        };
        let end = opened.boundary.qpc;
        let last = finish_paused_notifications(&mut self.native_context, &mut self.context, poll.receipt, closed.qpc, end, false)?;
        let discarded_context = discarded_context.saturating_add(last);
        // Drain against the original admission before Resume raises its floor.
        // Clipboard queue loss is distinct from suppressed window notifications.
        if let Some(loss) = self.native_context.take_paused_clipboard_loss(poll.receipt, end) {
            self.context.record_loss(loss, opened.boundary.time)?;
        }
        let reasons = self.boundaries.pause_interval_reasons(closed);
        let resumed = Receipt { qpc: opened.boundary.qpc, clock: opened.clock, boundary: opened.boundary, tick_anchor: None };
        let timing = ContextWriter::timing(resumed, opened.boundary.qpc)?
            .ok_or_else(|| unavailable("The input resume boundary is invalid"))?;
        let blind = blind_pause_rows(closed.time, opened.boundary.time, &reasons)
            .map_err(|_| unavailable("Encode an input blind row"))?;
        self.input.submit_boundary(opened.boundary.time, blind)?;
        let discontinuity = discontinuity_row(closed, opened.boundary.time, &reasons)
            .map_err(|_| unavailable("Encode a discontinuity row"))?;
        self.context.boundary(discontinuity, timing)?;
        let paused_slots = paused_slot_ranges(&ranges, closed.time, opened.boundary.time);
        let mut suppressed_health = self.context.take_paused_health();
        for (kind, count) in self.input.take_paused_health() {
            let total = suppressed_health.entry(kind).or_default();
            *total = total.saturating_add(count);
        }
        let mut resume = resume_row(&reasons, closed.time, &paused_slots, discarded_context, &suppressed_health)
            .map_err(|_| unavailable("Encode a resume row"))?;
        resume["capture_source"] = json!(if opened.elevated {
            crate::package::metadata::SelectedSourceKind::Elevated
        } else { crate::package::metadata::SelectedSourceKind::Ordinary });
        self.context.boundary(resume, timing)?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("pause_resume", "closed={closed:?} opened={:?} reasons={reasons:?} discarded_context={discarded_context}", opened.boundary);
        // Losses noticed during the pause now follow the resume row.
        self.context.resume();
        self.input.resume();
        self.native_context.resume();
        self.receiver.reopen(opened.boundary.time, resume_chord);
        if !opened.elevated {
            self.receiver.select_source(None);
        }
        self.elevated_visit = None;
        Ok(None)
    }

    /// Stop at `cutoff`: drain and certify the input prefix, shut the helper
    /// down and write the closing rows.
    async fn stop(
        self, cutoff: Option<AdmissionBoundary>, paused: Option<PausedAtStop>, registration: InputRegistration,
        remote: bool, input_settings: crate::capture::context::InputSettings, wait: &std::cell::Cell<Duration>,
    ) -> Result<InputPrefix, ProbeError> {
        // Bound in the pump's field order, so they drop as the pump's locals did.
        let Self {
            env, mut elevated_saves, mut receiver, mut native_context, mut source, mut helper, mut context,
            mut input, mut boundaries, mut controls, ..
        } = self;
        let session = env.session;
        env.frame_policy.clear();
        native_context.discard_elevated_clipboard(None);
        let stopped_qpc = cutoff.map_or_else(clock::qpc, |boundary| Ok(boundary.qpc))?;
        let limits = session.capture_drain_limits(boundaries.latest_limits());
        let mut elevated_close = match source.begin_stop(stopped_qpc, collector_stop_limit(limits)) {
            Ok(state) => state,
            Err(failure) => {
                if cutoff.is_some() { session.source_finalization_failed(failure); }
                None
            }
        };
        native_context.stop_enrichment();
        session.reject_pending_fixture_saves();
        let final_controls = controls.take();
        let closing = Closing::new(&mut boundaries, cutoff, paused)?;
        if let Some((_, receipt)) = closing.closed() {
            receiver.accept_controls(&final_controls, receipt, matches!(&closing, Closing::WhilePaused { .. }))?;
        }
        let limits = session.capture_drain_limits(boundaries.latest_limits());
        let until = limits.stop.map_or_else(|| Instant::now() + PAUSE_CERTIFICATION_WAIT, reserve_finalization);
        let mut shutdown = None;
        let mut helper_result = None;
        let mut accepted = Ok(());
        loop {
            if let Some(host) = &mut elevated_close {
                match source.poll_stop(host) {
                    Ok(true) => elevated_close = None,
                    Ok(false) => {}
                    Err(failure) => {
                        if cutoff.is_some() { session.source_finalization_failed(failure); }
                        elevated_close = None;
                    }
                }
            }
            let ordinary = closing.ordinary().filter(|(cutoff, _)| helper.is_live()
                && !receiver.certified_through(cutoff.time)
                && Instant::now() < certification_until(session, limits, until));
            if let Some((cutoff, receipt)) = ordinary {
                helper.poll_paused(&mut receiver, &mut native_context, env,
                    PausedPoll { receipt, cutoff, admitted: true, ordinary: true, retired: source.retired_ordinary == Some(cutoff.epoch) }, &mut boundaries)?;
            } else if let Some(child) = &mut helper.active && helper_result.is_none() {
                let step = (|| -> Result<bool, HelperError> {
                    if shutdown.is_none() {
                        child.notify(session.take_input_environment())?;
                        shutdown = Some(child.begin_shutdown(session.capture_drain_limits(boundaries.latest_limits()).stop)?);
                    }
                    child.poll_shutdown(shutdown.as_ref().expect("helper shutdown started"), |record| {
                        if let Some((cutoff, receipt)) = closing.ordinary() {
                            keep_first_error(&mut accepted, || receiver.accept_closing(record, receipt, cutoff,
                                source.retired_ordinary == Some(cutoff.epoch), &mut native_context));
                        }
                    })
                })();
                if !matches!(step, Ok(false)) { helper_result = Some(step.map(|_| ())); }
            }
            if elevated_close.is_none() && (!helper.is_live() || helper_result.is_some()) {
                if cutoff.is_none() || !native_context.enrichment_running() { break; }
                let deadline = session.capture_drain_limits(boundaries.latest_limits()).stop.unwrap_or(until);
                if Instant::now() >= deadline { break; }
            }
            service_again(wait, BOUNDARY_WAIT_STEP).await;
        }
        let staging_loss = source.take_staging_loss();
        if staging_loss.is_some() { receiver.note_native_gap(); }
        if let Some(shutdown) = helper_result {
            drop(helper.active.take());
            let ordinary = closing.ordinary();
            accepted?;
            match &shutdown {
                Ok(()) => devlog!("input", "standard helper shut down normally"),
                Err(error) => devlog!("input", "standard helper shutdown failed {}", error.devlog_detail()),
            }
            if shutdown.is_ok() {
                session.update_standard_evidence(|evidence| evidence.stopped = true);
                if ordinary.is_some() {
                    // The helper drained every producer and exited normally.
                    receiver.close_producers();
                }
            }
            if let Err(error) = shutdown {
                match &closing {
                    Closing::NoAdmission => return Err(error.into()),
                    Closing::Elevated { cutoff, .. } => note_inactive_helper_failure(session, error, cutoff.time),
                    Closing::Ordinary { cutoff, .. } => note_helper_failure(session, env.reports, &mut receiver, error, cutoff.time, true),
                    Closing::WhilePaused { cutoff, elevated, .. } => if *elevated {
                        note_inactive_helper_failure(session, error, cutoff.time);
                    } else {
                        note_helper_failure(session, env.reports, &mut receiver, error, cutoff.time, false);
                    },
                }
            }
        }
        if cutoff.is_some() && native_context.enrichment_running() {
            return Err(unavailable("The context location owner did not finish before Stop"));
        }
        let mut uncertified_closing_tail = None;
        if let Some((cutoff, receipt)) = closing.open() {
            let (certified, saves_certified) = if let Closing::Elevated { .. } = closing {
                elevated_lane::note_input_losses(&mut source, &mut receiver, staging_loss.as_ref(), receipt)?;
                elevated_lane::close_context_losses(&mut source, &mut receiver, &mut context, receipt, cutoff)?;
                elevated_saves.closing_checkpoints(&final_controls);
                let (time, visit) = drain_elevated_prefix(&mut source, &mut receiver, &mut native_context, receipt, cutoff, session)?;
                (Some(time), visit)
            } else { (None, None) };
            elevated_saves.poll(saves_certified, receipt, cutoff.qpc, env, &mut native_context, &mut context, true)?;
            uncertified_closing_tail = describe_tail(&receiver, &mut source, session, receipt, cutoff, certified);
            if let Some(certified) = certified {
                receiver.interrupt_certified(certified, cutoff.time, HeldBoundary::Stop);
            } else {
                receiver.interrupt(cutoff.time, HeldBoundary::Stop);
            }
            // Reported before the final drain, so its input health row is written.
            for producer in receiver.take_hook_reports() {
                note_helper_failure(session, env.reports, &mut receiver, HelperError::SuspectedHookLoss(producer), cutoff.time, true);
            }
            // Open input blind intervals end at the cutoff (already closed at a pause).
            if certified.is_none() { native_context.close_input_visit(receipt, cutoff.qpc)?; }
            receiver.close_blinds(cutoff.time);
            receiver.publish(&mut native_context, &mut input, receipt, cutoff.time, true)?;
            receiver.finish_still_prefix(cutoff.time, true);
            session.mark_input_prefix(cutoff);
            // seal() drains this stream and performs the final OS flush.
        }
        elevated_saves.close();
        if let Some((cutoff, receipt)) = closing.closed() {
            let stopped = match boundaries.stop_receipt() {
                Some(stop) => stop,
                None if matches!(&closing, Closing::WhilePaused { .. }) => return Err(unavailable("Missing end of input pause")),
                None => cutoff,
            };
            if input.published().is_some_and(|last| last > cutoff.time)
                || context.last_receipt().is_some_and(|last| last > stopped.qpc)
            {
                return Err(unavailable("An input or context record was received after its closing boundary"));
            }
            if closing.open().is_some() && let Some(timing) = ContextWriter::timing(receipt, cutoff.qpc)? {
                context.boundaries(native_context.close_hung_observation(), timing)?;
                for event in native_context.finish_cursor(cutoff.qpc, receipt.clock, wait).await {
                    context.event(event, timing)?;
                }
            }
            if matches!(&closing, Closing::WhilePaused { .. }) {
                finish_paused_notifications(&mut native_context, &mut context, receipt, cutoff.qpc, stopped.qpc, true)?;
            }
            for loss in native_context.closing_losses(receipt, stopped.qpc) {
                context.record_loss(loss, stopped.time)?;
            }
            if let Some(timing) = ContextWriter::timing(receipt, stopped.qpc)? {
                if let Some(loss) = staging_loss {
                    publish_staging_loss(&mut context, &loss, timing)?;
                }
                let paused_slots = if let Closing::WhilePaused { reasons, ranges, .. } = &closing {
                    // The input stream closed at the pause cutoff: the blind rows of
                    // the pause up to Stop are admitted there.
                    let blind = blind_pause_rows(cutoff.time, stopped.time, reasons)
                        .map_err(|_| unavailable("Encode an input blind row"))?;
                    input.submit_boundary(cutoff.time, blind)?;
                    Some(paused_slot_ranges(ranges, cutoff.time, stopped.time))
                } else { None };
                let mut stop = json!({
                    "kind": "recorder_control", "command": "stop_boundary",
                    "cutoff_t_us": cutoff.time, "stop_t_us": stopped.time, "paused_slots": paused_slots,
                    "capture_source": if matches!(&closing, Closing::Elevated { .. } | Closing::WhilePaused { elevated: true, .. }) {
                        crate::package::metadata::SelectedSourceKind::Elevated
                    } else { crate::package::metadata::SelectedSourceKind::Ordinary },
                });
                if let Some(before) = receiver.elevated_hook_loss() {
                    stop["required_hook_first_uncovered_qpc"] = json!(before);
                }
                context.boundary(stop, timing)?;
            }
            publish_controls(final_controls, receipt, stopped.qpc, &mut context, |_, _| None)?;
            let limits = session.capture_drain_limits(boundaries.latest_limits());
            let mut cuts = source.coverage.take_input_cuts(receipt.clock)?;
            cuts.append(&mut native_context.input_cuts);
            let deadline = limits.finalization.into_iter().chain(limits.forced).min();
            context.revoke(cuts.clone(), deadline);
            input.revoke(cuts, deadline);
            input.seal(cutoff.time)?;
            context.seal(stopped.time)?;
        } else if input.published().is_some() || context.last_receipt().is_some() {
            return Err(unavailable("The admitted input prefix has no closing boundary"));
        }
        let (devices, device_inventory_truncated) = receiver.finish_inventory()?;
        let pen = pen_capture(receiver.pen_observation(), registration, remote, devices.as_slice(), device_inventory_truncated);
        let hook_loss = receiver.hook_loss();
        Ok(InputPrefix {
            cutoff,
            capture: Some(InputCapture {
                registration, pen: Some(pen), publication: InputPublication::ApprovedReceiptGate, settings: Some(input_settings),
                transport_overflow: receiver.overflowed(), devices: Some(devices), device_inventory_truncated,
                keyboard_hook_loss_suspected: hook_loss.keyboard, pointer_hook_loss_suspected: hook_loss.pointer,
                uncertified_closing_tail, blind: None, optional_unavailable: receiver.optional_unavailable(),
            }),
        })
    }
}

fn finish_paused_notifications(native: &mut Context<'_>, context: &mut ContextWriter, receipt: Receipt,
    start: QpcTick, end: QpcTick, stopping: bool,
) -> Result<u64, ProbeError> {
    let mut count = native.discard_paused_notifications(start, end);
    if let Some((loss, suppressed)) = native.take_paused_window_loss(receipt, start, end, stopping)? {
        context.record_loss(loss, receipt.clock.time(end)?)?;
        count = count.saturating_add(suppressed);
    }
    context.record_suppressed(SuppressionClass::Pause, count);
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("pause_loss", "start={start:?} end={end:?} stopping={stopping} suppressed_batch={count}");
    Ok(count)
}

/// Wait up to [`READY_WAIT`] for the helper's registrations. `None` when the
/// session closed first; the helper is then shut down.
async fn await_registration(helper: &mut InputHelper, session: &WorkerSession, boundaries: &mut super::pipeline::InputPrefix, wait: &std::cell::Cell<Duration>) -> Result<Option<InputRegistration>, ProbeError> {
    let deadline = Instant::now() + READY_WAIT;
    loop {
        if boundaries.stopped()? {
            helper.notify(session.take_input_environment())?;
            let close = helper.begin_shutdown(session.capture_drain_limits(boundaries.latest_limits()).stop)?;
            while !helper.poll_shutdown(&close, drop)? { service_again(wait, BOUNDARY_WAIT_STEP).await; }
            session.update_standard_evidence(|evidence| evidence.stopped = true);
            return Ok(None);
        }
        if let Some(registration) = helper.poll_status()? {
            return Ok(Some(registration));
        }
        if let Some(code) = helper.exit_code()? {
            // The child may have published a reason immediately before exit.
            helper.poll_status()?;
            return Err(HelperError::UnexpectedExit(code).into());
        }
        if Instant::now() >= deadline {
            return Err(HelperError::ReadyTimeout.into());
        }
        service_again(wait, Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

fn remote_session() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
    // SAFETY: GetSystemMetrics takes a metric index by value and has no other preconditions.
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

/// Run `step` unless an earlier step of the same batch failed; the batch
/// keeps its first error.
fn keep_first_error(first: &mut Result<(), ProbeError>, step: impl FnOnce() -> Result<(), ProbeError>) {
    if first.is_ok() {
        *first = step();
    }
}

fn describe_tail(
    receiver: &receiver::Receiver, source: &mut Selector<'_>, session: &WorkerSession,
    receipt: Receipt, cutoff: AdmissionBoundary, certified: Option<SessionTimeUs>,
) -> Option<UncertifiedInputTail> {
    if certified.is_some() {
        if receiver.synchronization_qpc().is_none() {
            source.note_blind(receipt.boundary.epoch, receipt.boundary.qpc, SourceBlindReason::ElevatedOpening(CoverageReason::Opening));
        }
        source.finish_blind(receipt.boundary, receipt.clock, cutoff.qpc);
    } else if let Some(synchronized) = receiver.synchronization_qpc()
        && let (Ok(start), Some(before)) = (receipt.clock.time(synchronized.max(receipt.boundary.qpc)), receiver.unresolved_before())
    {
        session.ordinary_coverage(cutoff.epoch, start, before.min(cutoff.time));
    }
    let last = source.coverage.finish(session, Some(cutoff));
    let mut tail = receiver.uncertified_tail(receipt.boundary.time, cutoff.time, certified)?;
    if certified.is_some() && let Some(before) = last {
        tail.first_t_us = tail.first_t_us.max(before);
        if tail.first_t_us >= cutoff.time { return None; }
    }
    let failure = session.source_failure();
    tail.reason = Some(input_tail_reason(
        receiver.elevated_hook_loss().is_some(), failure, certified.is_some(), receiver.synchronization_qpc().is_some(),
    ));
    session.record_uncertified_tail(cutoff.epoch, tail);
    Some(tail)
}

/// The context `input_source_loss` row of a Recorder staging overflow (E3).
fn publish_staging_loss(context: &mut ContextWriter, loss: &InputStagingLoss, timing: InputTiming) -> Result<(), ProbeError> {
    let row = staging_loss_row(loss).map_err(|_| unavailable("Encode an input source loss row"))?;
    context.boundary(row, timing)
}

fn note_inactive_helper_failure(session: &WorkerSession, error: HelperError, at: SessionTimeUs) {
    // An inactive helper has no admitted interval to mark blind.
    let failure = error.runtime_failure(at, at);
    devlog!("input", "inactive helper failure {} operation={:?} native_code={:?} reason={:?} at_us={}",
        error.devlog_detail(), failure.operation, failure.failure.native_code(), failure.reason, at.0);
    session.update_standard_evidence(|evidence| {
        evidence.inactive_transport_failure.get_or_insert(failure.reason);
    });
}

/// An input activity loss (§6.2 rows 10–12). Its blind interval starts at the
/// earliest missing receipt; `health` also writes the input health row.
fn note_helper_failure(
    session: &WorkerSession, reports: Option<&super::pipeline::channel::Sender<RecordingReport>>, receiver: &mut receiver::Receiver,
    error: HelperError, at: SessionTimeUs, health: bool,
) {
    let first_missing = match &error {
        HelperError::SuspectedHookLoss(producer) => receiver.hook_lost_at(*producer).unwrap_or(at),
        _ => receiver.earliest_missing(at),
    };
    let failure = error.runtime_failure(at, first_missing);
    let first = receiver.first_failure(failure.operation);
    devlog!("input", "helper failure {} operation={:?} native_code={:?} reason={:?} at_us={} first_missing_us={} order={first:?} health={health}",
        error.devlog_detail(), failure.operation, failure.failure.native_code(), failure.reason, at.0, failure.first_missing.0);
    let Some(order) = first else { return };
    session.input_failed(order, failure);
    if health {
        receiver.note_failure_health(&failure);
    }
    RecordingReport::Input(failure).submit(session, reports);
}

fn publish_controls(
    controls: ControlPrefix,
    receipt: Receipt,
    observed: QpcTick,
    context: &mut ContextWriter,
    mut checkpoint: impl FnMut(RequestId, QpcTick) -> Option<SaveWindowContext>,
) -> Result<(), ProbeError> {
    let Some(timing) = ContextWriter::timing(receipt, observed)? else { return Ok(()) };
    for record in controls.records {
        for loss in [record.loss, record.stall].into_iter().flatten() {
            let event = json!({
                "kind": "recorder_control_gap",
                "index": context.next_index(),
                "admitted_100ns": timing.admitted_100ns,
                "dropped": loss.count,
                "first_control_receipt_t_us": receipt.clock.time(loss.first)?,
                "last_control_receipt_t_us": receipt.clock.time(loss.last)?,
            });
            context.boundary(event, timing)?;
        }
        let Some(notice) = record.notice else { continue };
        let activation = notice.activation;
        let request = matches!(notice.outcome, ControlOutcome::CheckpointRequested)
            .then(|| activation.checkpoint().id);
        let save_context = request.and_then(|id| checkpoint(id, activation.at));
        let event = json!({
            "kind": "recorder_control",
            "index": context.next_index(),
            "admitted_100ns": timing.admitted_100ns,
            "command": activation.action,
            "outcome": notice.outcome,
            "request_id": request,
            "save_context": save_context,
            "control_receipt_t_us": receipt.clock.time(activation.at)?,
        });
        context.boundary(event, timing)?;
    }
    Ok(())
}

/// Context losses as typed gap entries of the context stream, and context
/// health rows; an auxiliary activity loss is also an L-auxiliary report (C3).
fn publish_context_health(
    native: &mut Context<'_>, context: &mut ContextWriter, session: &WorkerSession, receipt: Receipt, observed: QpcTick,
) -> Result<(), ProbeError> {
    use crate::{package::{journal::HealthRecord, metadata::LostActivity}, session::fault::FaultReport};
    let Some(timing) = ContextWriter::timing(receipt, observed)? else { return Ok(()) };
    for loss in native.take_losses(receipt, observed) {
        context.record_loss(loss, timing.time.recv_t_us)?;
    }
    for health in native.take_health() {
        let at = receipt.clock.time(health.at.max(receipt.boundary.qpc))?;
        context.submit_health(HealthRecord {
            kind: health.kind, failure: health.failure, detected: at, first_affected: Some(at),
            ongoing: health.activity_lost, monitor: None, count: health.count,
        })?;
        if health.activity_lost {
            session.report_fault(FaultReport::activity(LostActivity::Auxiliary, health.failure, None, Some(at)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod control_journal_tests {
    use super::*;
    use crate::{package::journal::JournalOwner, protocol::{AdmissionEpoch, ClockOrigin,
        MessageTickMs, QpcFrequency, StreamId}, session::hotkey::{ControlNotice, HotkeyActivation, RecorderAction}};

    #[test]
    fn collector_stop_keeps_the_earliest_published_limit() {
        use super::super::pipeline::DrainLimits;
        let early = Instant::now();
        let late = early + Duration::from_secs(2);
        let stop = DrainLimits { stop: Some(late), ..Default::default() };
        assert_eq!(collector_stop_limit(DrainLimits::default()), None);
        assert_eq!(collector_stop_limit(stop), Some(late));
        assert_eq!(collector_stop_limit(DrainLimits { forced: Some(early), ..Default::default() }), Some(early));
        assert_eq!(collector_stop_limit(DrainLimits { forced: Some(early), ..stop }), Some(early));
        assert_eq!(collector_stop_limit(DrainLimits { stop: Some(early), forced: Some(late), ..stop }), Some(early));
    }

    #[test]
    fn pause_keeps_the_first_video_position_per_monitor_across_polls() {
        let (send, mut receive) = super::super::pipeline::channel::channel_with_capacity(Default::default(), 2);
        let mut ranges = Vec::new();
        let closed = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(100), time: SessionTimeUs(10) };
        let first = PausedVideo { monitor: MonitorId(1), first_paused_slot: 17, fps: 30 };
        let second = PausedVideo { monitor: MonitorId(2), first_paused_slot: 40, fps: 60 };
        send.send((AdmissionBoundary { epoch: AdmissionEpoch(1), ..closed }, second));
        send.send((AdmissionBoundary { qpc: QpcTick(99), ..closed }, first));
        receive_video_boundaries(&mut receive, closed, &mut ranges);
        assert!(ranges.is_empty());
        send.send((closed, first));
        receive_video_boundaries(&mut receive, closed, &mut ranges);
        assert_eq!(ranges.len(), 1);
        send.send((closed, PausedVideo { first_paused_slot: 18, fps: 15, ..first }));
        send.send((closed, second));
        receive_video_boundaries(&mut receive, closed, &mut ranges);
        assert_eq!(ranges.len(), 2);
        let resumed = SessionTimeUs(1_000_010);
        assert_eq!(ranges[0].end_exclusive(closed.time, resumed), Some(47));
        assert_eq!(ranges[1].end_exclusive(closed.time, resumed), Some(100));
        assert_eq!(ranges[0].end_exclusive(closed.time, closed.time), Some(17));
        let stopped = SessionTimeUs(1_000_011);
        assert_eq!(ranges[0].end_exclusive(closed.time, stopped), Some(48));
        assert_eq!(ranges[1].end_exclusive(closed.time, stopped), Some(101));
        ranges.clear();
        send.send((closed, second));
        send.send((closed, first));
        receive_video_boundaries(&mut receive, closed, &mut ranges);
        assert_eq!([ranges[0].monitor, ranges[1].monitor], [first.monitor, second.monitor]);
    }

    #[test]
    fn ordinary_return_and_closing_packets_obey_the_retired_opening() {
        let epoch = AdmissionEpoch(1);
        assert!(matches!(Lane::ordinary(epoch, None, true), Lane::OrdinaryLive));
        for allowed in [false, true] {
            assert!(matches!(Lane::ordinary(epoch, Some(epoch), allowed), Lane::Latched));
        }
        let next = AdmissionEpoch(2);
        assert!(matches!(Lane::ordinary(next, Some(epoch), false), Lane::Inactive));
        assert!(matches!(Lane::ordinary(next, Some(epoch), true), Lane::OrdinaryLive));
        let cutoff = AdmissionBoundary { epoch, qpc: QpcTick(20), time: SessionTimeUs(20) };
        assert!(matches!(Lane::closing_packet(true, QpcTick(19), cutoff), Lane::Latched));
        assert!(matches!(Lane::closing_packet(false, QpcTick(19), cutoff), Lane::OrdinaryLive));
        for at in [QpcTick(20), QpcTick(21)] {
            assert!(matches!(Lane::closing_packet(true, at, cutoff), Lane::Inactive));
        }
    }

    #[test]
    fn paused_losses_follow_the_published_boundary_once() {
        use crate::package::outcome::{GapRecord, LossReason};
        use super::super::context::{admitted_gap, tests::paused_fixture};
        use screen_fix_native_observation::LossSpan;
        for (stopping, flush_first) in [(false, false), (false, true), (true, false)] {
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("screen-fix-pause-{}-{nonce}.jsonl", std::process::id()));
            let (ingress, journal) = JournalOwner::spawn(StreamId::Context, path.clone(),
                |_| {}).unwrap();
            let mut context = ContextWriter::new(ingress);
            let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
            let boundary = |epoch, t| AdmissionBoundary { epoch: AdmissionEpoch(epoch), qpc: QpcTick(t), time: SessionTimeUs(t) };
            let closed = boundary(1, 10);
            let end = boundary(2, 30);
            let receipt = Receipt { clock, boundary: boundary(1,0), qpc: closed.qpc, tick_anchor: None };
            let timing = |r: Receipt| ContextWriter::timing(r, r.qpc).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let reasons = [PauseReason::Sleep];
            let mut pause = pause_row(&reasons, closed.time, None, &[], false, None).unwrap();
            pause["capture_source"] = json!("ordinary");
            context.boundary(pause, timing(receipt)).unwrap_or_else(|e| panic!("{e}"));
            context.pause();
            let (gap, known) = paused_fixture(receipt, closed.qpc, end.qpc, stopping);
            assert_eq!(known, 3);
            context.record_loss(gap, end.time).unwrap_or_else(|e| panic!("{e}"));
            context.record_suppressed(SuppressionClass::Pause, known);
            context.offer_gap(end.time).unwrap_or_else(|e| panic!("{e}"));
            if stopping {
                let stop = json!({"kind":"recorder_control","command":"stop_boundary","cutoff_t_us":closed.time,
                    "stop_t_us":end.time,"paused_slots":[],"capture_source":"ordinary"});
                context.boundary(stop, timing(Receipt { qpc: end.qpc, ..receipt })).unwrap_or_else(|e| panic!("{e}"));
            } else {
                let opened = Receipt { qpc: end.qpc, boundary: end, ..receipt };
                context.boundary(discontinuity_row(closed, end.time, &reasons).unwrap(), timing(opened)).unwrap_or_else(|e| panic!("{e}"));
                let mut resume = resume_row(&reasons, closed.time, &[], known, &context.take_paused_health()).unwrap();
                resume["capture_source"] = json!("ordinary");
                context.boundary(resume, timing(opened)).unwrap_or_else(|e| panic!("{e}"));
                context.resume();
                if flush_first { context.offer_gap(end.time).unwrap_or_else(|e| panic!("{e}")); }
                let late_source = screen_fix_native_observation::LossCounter::default();
                late_source.note(LossSpan { first: QpcTick(16), last: QpcTick(17), count: 2 });
                let late = late_source.take().unwrap();
                assert!(late_source.take().is_none());
                let gap = admitted_gap(LossReason::NotificationOverflow, late, opened, QpcTick(40)).unwrap();
                context.record_loss(gap, SessionTimeUs(40)).unwrap_or_else(|e| panic!("{e}"));
                for _ in 0..2 { context.offer_gap(SessionTimeUs(40)).unwrap_or_else(|e| panic!("{e}")); }
            }
            context.seal(if stopping { end.time } else { SessionTimeUs(40) }).unwrap_or_else(|e| panic!("{e}"));
            let summary = journal.finish().unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let rows: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(rows[0]["kind"], "pause");
            let first_gap = if stopping {
                assert_eq!(rows[1]["command"], "stop_boundary");
                assert_eq!(rows[1]["cutoff_t_us"], 10);
                2
            } else {
                assert_eq!(rows[1]["kind"], "discontinuity");
                assert_eq!(rows[2]["kind"], "resume");
                assert_eq!(rows[2]["suppressed_context_notifications"], 3);
                3
            };
            let mut total = 0;
            for (index, row) in rows[first_gap..].iter().enumerate() {
                assert_eq!(row["kind"], "gap");
                let record: GapRecord = serde_json::from_value(row.clone()).unwrap();
                assert_eq!(record.reason, LossReason::NotificationOverflow);
                assert!(record.is_valid(SessionTimeUs(row["recv_t_us"].as_i64().unwrap())));
                let (first, last) = if index == 0 { (11, 31) } else { (16, 17) };
                assert_eq!((record.first_qpc, record.last_qpc), (Some(QpcTick(first)), Some(QpcTick(last))));
                let expected = if index > 0 { 2 } else if stopping || flush_first { 5 } else { 7 };
                assert_eq!(record.count, Some(expected));
                total += record.count.unwrap();
            }
            assert_eq!(summary.suppressed_by_class[&SuppressionClass::Pause], 3);
            assert_eq!(summary.gap_rows, if flush_first { 2 } else { 1 });
            assert_eq!(summary.dropped, total);
            assert_eq!(total, if stopping { 5 } else { 7 });
            println!("PERF_PAUSE journal stop={stopping} flush_first={flush_first} known={known} gaps={} dropped={total}", summary.gap_rows);
        }
    }

    #[test]
    fn repeat_start_records_command_outcome_and_original_receipt() {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-control-{}-{nonce}.jsonl", std::process::id()));
        let (ingress, journal) = JournalOwner::spawn(StreamId::Context, path.clone(), |_| {}).unwrap();
        let mut context = ContextWriter::new(ingress);
        let clock = ClockOrigin { origin_qpc: QpcTick(100), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) };
        let open = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: clock.origin_qpc, time: SessionTimeUs(0) };
        let receipt = Receipt { clock, boundary: open, qpc: QpcTick(150), tick_anchor: None };
        let activation = HotkeyActivation { action: RecorderAction::Start, sequence: 2, at: QpcTick(120),
            message_tick: MessageTickMs(10), virtual_key: 0x78 };
        let batch = ControlPrefix::from(ControlNotice { activation, outcome: ControlOutcome::AlreadyStartingOrRecording });
        publish_controls(batch, receipt, receipt.qpc, &mut context, |_, _| panic!("unexpected checkpoint"))
            .unwrap_or_else(|error| panic!("{error}"));
        let stop = HotkeyActivation { action: RecorderAction::Stop, sequence: 5, at: QpcTick(135), ..activation };
        let mut tail = ControlPrefix::from(ControlNotice { activation: stop, outcome: ControlOutcome::StopRequested });
        tail.records[0].loss = Some(crate::session::hotkey::ControlLoss {
            first: QpcTick(125), last: QpcTick(130), count: Some(2),
        });
        publish_controls(tail, receipt, receipt.qpc, &mut context, |_, _| panic!("unexpected checkpoint"))
            .unwrap_or_else(|error| panic!("{error}"));
        drop(context);
        journal.finish().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let rows: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(rows.len(), 3);
        let row = &rows[0];
        assert_eq!(row["kind"], "recorder_control");
        assert_eq!(row["command"], "start");
        assert_eq!(row["outcome"], "already_starting_or_recording");
        assert_eq!(row["control_receipt_t_us"], 20);
        assert_eq!(row["recv_t_us"], 50);
        assert!(row["request_id"].is_null());
        assert_eq!(rows[1]["kind"], "recorder_control_gap");
        assert_eq!(rows[1]["dropped"], 2);
        assert_eq!(rows[1]["first_control_receipt_t_us"], 25);
        assert_eq!(rows[1]["last_control_receipt_t_us"], 30);
        assert_eq!(rows[2]["command"], "stop");
        assert_eq!(rows[2]["outcome"], "stop_requested");
        assert_eq!(rows[2]["control_receipt_t_us"], 35);
    }
}

#[cfg(test)]
mod motion_comparison;

#[cfg(all(test, feature="dev-log"))]
pub(in crate::platform::windows) use gate::compare_native_gate;
