//! The lifecycle transitions: start, pause, resume and stop, the pause prefix
//! that a resume waits for, and the clock anchors sampled while admitting.

use std::time::{Duration, Instant};

use crate::{
    CaptureError,
    devlog::devlog,
    package::{
        diagnostics::{Failure, FailureComponent},
        metadata::{ClockAnchor, SourceBlindInterval},
        outcome::HealthKind,
    },
    platform::windows::clock,
    protocol::{AdmissionEpoch, ClockOrigin, ClockRangeError, QpcTick},
    session::{AdmissionBoundary, PauseReason, SessionPhase, fault::FaultReport, labels::pause_blind_reason},
    util::keep_earlier,
};

use super::{
    AwakeElapsed, AwakeMark, Controller, controller_error, controller_qpc, controller_utc_anchor, failure,
    facts::{Facts, PausePrefix, SuspendBound},
    lifecycle::{FramesOpening, Lifecycle},
    source::{SelectedSource, clear_source_status, prepare_source, push_source_blind, select_source},
    worker::PauseProducer,
};

const UTC_INTERVAL_SECONDS: i64 = 60;
const STOP_BUDGET: Duration = Duration::from_secs(10);
/// The pause producers: input, stills, and capture and video for each monitor.
const fn pause_producer_count(monitors: usize) -> usize {
    monitors * 2 + 2
}

impl Controller<'_> {
    /// Assert or clear one pause reason. The first reason pauses a recording
    /// at a new cutoff; a reason that is not the elevation transition also
    /// cancels the source preparation.
    pub(super) fn set_pause(&mut self, reason: PauseReason, active: bool) -> Result<(), CaptureError> {
        self.set_pause_at(reason, active, None)
    }

    pub(super) fn set_pause_at(&mut self, reason: PauseReason, active: bool, observed: Option<QpcTick>) -> Result<(), CaptureError> {
        let lifecycle = self.lifecycle;
        let facts = &mut *self.facts;
        if lifecycle.closing() { return Ok(()); }
        let changed = if active { facts.pause.reasons.insert(reason) } else { facts.pause.reasons.remove(&reason) };
        #[cfg(feature = "dev-log")]
        devlog!("pause_change", "reason={reason:?} active={active} observed={observed:?} applied={:?} changed={changed} current={:?} closed={:?}",
            clock::qpc().ok(), facts.pause.reasons, facts.bounds.closed);
        if !changed {
            return Ok(());
        }
        devlog!("session", "pause reason={reason:?} active={active} phase={:?} reasons={:?}", facts.status.phase, facts.pause.reasons);
        if active && reason != PauseReason::ElevationTransition {
            facts.source.cancel_preparation(lifecycle);
            if facts.status.phase != SessionPhase::Recording { clear_source_status(facts); }
        }
        if facts.status.phase == SessionPhase::Paused {
            let pause = &mut facts.pause;
            let previous = pause.prefix.reasons.len();
            pause.prefix.reasons.extend(pause.reasons.iter().copied());
            if pause.prefix.reasons.len() != previous && let Some(closed) = facts.bounds.closed {
                lifecycle.pipeline_notify().publish_input_boundary(super::super::pipeline::Boundaries {
                    pause_reasons: Some((closed, facts.pause.prefix.reasons.iter().copied().collect())), ..Default::default()
                });
            }
        } else if facts.status.phase == SessionPhase::Recording && !facts.pause.reasons.is_empty()
            && let (Some(origin), Some(opened)) = (facts.bounds.origin.get().copied(), facts.bounds.opened)
        {
            facts.source.close_elevated(opened.epoch);
            let cutoff = match observed {
                Some(at) => at.max(opened.qpc),
                None => controller_qpc()?,
            };
            let closed = boundary(origin, cutoff, opened.epoch)?;
            let anchor = controller_utc_anchor()?;
            if lifecycle.closing() { return Ok(()); }
            frames_opening(lifecycle)?.send(super::super::video::FramesAdmission::Closed(opened));
            facts.close_source_interval(closed);
            publish_epoch(lifecycle, opened, facts.source.elevated_epoch, Some(closed.time));
            facts.clock.utc_anchors.push(ClockAnchor { admission_epoch: closed.epoch, sample: anchor });
            facts.status.phase = SessionPhase::Paused;
            lifecycle.pipeline_notify().publish_boundaries(super::super::pipeline::Boundaries {
                pause_reasons: Some((closed, facts.pause.reasons.iter().copied().collect())),
                cutoff: Some((closed, super::super::pipeline::InputOpening { boundary: opened, elevated: facts.source.elevated_epoch == Some(opened.epoch), tick_anchor: facts.bounds.closing_tick_anchor })), ..Default::default()
            });
            clear_source_status(facts);
            facts.pause.prefix = PausePrefix { reasons: facts.pause.reasons.clone(), ..PausePrefix::default() };
            let started = controller_qpc()?;
            facts.pause.prefix.started = Some(AwakeMark { qpc: started, suspends: lifecycle.environment.power.controller.receive(&mut facts.clock.power).sequence });
            devlog!("session", "phase Recording -> Paused closed={closed:?} reasons={:?}", facts.pause.reasons);
        }
        lifecycle.pipeline_notify().publish(super::super::pipeline::Event::Control);
        Ok(())
    }

    /// Follow the producers' pause prefixes. A suspend wait ends once every video
    /// producer has finished, or once the system has resumed, with one health row
    /// for each monitor whose video prefix is still open. `pause_finished`
    /// receives the pause cutoff once every producer has finished.
    pub(super) fn track_pause_prefix(&mut self) {
        let session = self.session;
        let monitors = session.config().monitors();
        let facts = &mut *self.facts;
        if facts.status.phase != SessionPhase::Paused {
            return;
        }
        if facts.pause.suspend.watch_segments && let Some(deadline) = facts.pause.suspend.cleanup {
            let closed = &facts.pause.prefix.video;
            if Instant::now() >= deadline || monitors.iter().all(|monitor| closed.contains_key(&monitor.id)) {
                let late: Vec<_> = monitors.iter().map(|monitor| monitor.id)
                    .filter(|id| closed.get(id).is_none_or(|at| *at > deadline)).collect();
                facts.pause.suspend.watch_segments = false;
                for monitor in late {
                    facts.push_health(HealthKind::SuspendFinalizeLate,
                        Failure::new(FailureComponent::Video, "Finish the suspended video segment", None), Some(monitor), false);
                }
            }
        }
        if facts.pause.prefix.finished.iter().filter(|producer| matches!(producer, PauseProducer::Video(_))).count() == monitors.len() {
            let had_limit = facts.pause.suspend.cleanup.is_some();
            facts.pause.suspend = SuspendBound::default();
            if had_limit {
                self.lifecycle.publish_correction_limits(facts);
                self.lifecycle.pipeline_notify().publish_suspend_limits(facts.drain_limits());
            }
        }
        if facts.pause.prefix.input == facts.bounds.closed
            && facts.pause.prefix.video_ranges.len() == monitors.len()
            && facts.pause.prefix.finished.len() == pause_producer_count(monitors.len()) {
            #[cfg(feature = "dev-log")]
            if facts.pause.prefix.started.is_some() {
                devlog!("pause_prefix", "complete cutoff={:?} qpc={:?} producers={} reasons={:?}",
                    facts.bounds.closed, clock::qpc().ok(), facts.pause.prefix.finished.len(), facts.pause.prefix.reasons);
            }
            self.pause_finished = facts.bounds.closed;
            facts.pause.prefix.started = None;
        }
    }

    /// The pause prefix has stayed open for the Stop budget, sleep excluded.
    pub(super) fn pause_overdue(&mut self) -> Result<bool, CaptureError> {
        let facts = &mut *self.facts;
        let now = controller_qpc()?;
        let finished = &facts.pause.prefix.finished;
        let unrelated_finished = finished.contains(&PauseProducer::Input)
            && self.session.config().monitors().iter().all(|monitor| finished.contains(&PauseProducer::Video(monitor.id))
                && (finished.contains(&PauseProducer::Capture(monitor.id))
                    || facts.still_drains.get(&monitor.id).is_some_and(|until| Instant::now() < *until)));
        if unrelated_finished && facts.still_drains.values().any(|until| Instant::now() < *until) { return Ok(false); }
        Ok(facts.pause.prefix.started.is_some_and(|started| matches!(
            self.lifecycle.environment.power.controller.receive(&mut facts.clock.power).since(started, now, self.frequency),
            AwakeElapsed::Known(elapsed) if elapsed >= STOP_BUDGET)))
    }

    /// Reopen admission after a finished pause: at once when no reason remains, or
    /// with the newly selected source when only the elevation transition holds the
    /// pause. True when the pause was handed to `resume`.
    pub(super) fn reopen_finished_pause(&mut self, handoff: bool, finished: AdmissionBoundary) -> Result<bool, CaptureError> {
        if !handoff {
            if !self.facts.pause.reasons.is_empty() {
                return Ok(false);
            }
            return self.resume(finished, None);
        }
        let selected = {
            let facts = &mut *self.facts;
            if !facts.pause.reasons.iter().all(|reason| *reason == PauseReason::ElevationTransition) {
                return Ok(false);
            }
            prepare_source(self.lifecycle, facts)?;
            facts.source.ready.take()
        };
        let Some(selected) = selected.filter(SelectedSource::current) else {
            return Ok(false);
        };
        self.resume(finished, Some(selected))
    }

    /// `Starting` → `Recording`: sample the clock origin and open the first epoch.
    pub(super) fn start(&mut self, selected: Option<SelectedSource>) -> Result<bool, CaptureError> {
        let lifecycle = self.lifecycle;
        if lifecycle.closing() {
            return Ok(false);
        }
        let anchor = controller_utc_anchor()?;
        let origin = ClockOrigin { origin_qpc: anchor.qpc, qpc_frequency: self.frequency };
        let epoch = selected.as_ref().map_or(AdmissionEpoch(1), |source| source.epoch);
        let boundary = boundary(origin, anchor.qpc, epoch)?;
        let tick_anchor = clock::message_tick_anchor().map_err(controller_error)?;
        let facts = &mut *self.facts;
        if lifecycle.closing() {
            return Ok(false);
        }
        if selected.as_ref().is_some_and(|source| !source.pending(facts)) {
            return Ok(false);
        }
        let frames = frames_opening(lifecycle)?;
        facts.clock.tick_anchor = Some(tick_anchor);
        facts.clock.utc_anchors.push(ClockAnchor { admission_epoch: boundary.epoch, sample: anchor });
        facts.bounds.origin.set(origin).map_err(|_| failure("Start recording", "The attempt clock was already initialized"))?;
        facts.bounds.opened = Some(boundary);
        let change = select_source(facts, epoch, selected);
        facts.status.phase = SessionPhase::Recording;
        facts.status.countdown_seconds = None;
        #[cfg(feature = "dev-log")]
        crate::devlog::mark_start(boundary, self.frequency);
        lifecycle.publish_correction_limits(facts);
        publish_epoch(lifecycle, boundary, facts.source.elevated_epoch, None);
        frames.send(super::super::video::FramesAdmission::Recording(boundary));
        lifecycle.pipeline_notify().publish_boundaries(super::super::pipeline::Boundaries {
            origin: Some(origin), cancelled_preparation: Some(epoch), source_change: Some(change),
            input_opening: Some(super::super::pipeline::InputOpening { boundary, elevated: facts.source.elevated_epoch == Some(boundary.epoch), tick_anchor: Some(tick_anchor) }), ..Default::default()
        });
        lifecycle.close_startup_checks();
        Ok(true)
    }

    /// `Paused` → `Recording` at a new epoch, once every producer finished the
    /// pause at `finished`.
    fn resume(&mut self, finished: AdmissionBoundary, selected: Option<SelectedSource>) -> Result<bool, CaptureError> {
        let lifecycle = self.lifecycle;
        let facts = &*self.facts;
        if lifecycle.closing() || facts.status.phase != SessionPhase::Paused || facts.bounds.closed != Some(finished) {
            return Ok(false);
        }
        let origin = facts.bounds.origin.get().copied()
            .ok_or_else(|| failure("Resume recording", "The session clock is missing."))?;
        let epoch = match selected.as_ref() {
            Some(source) => source.epoch,
            None => facts.source.epoch.checked_add(1).map(AdmissionEpoch)
                .ok_or_else(|| failure("Resume recording", "The admission epoch overflowed."))?,
        };
        let resume_anchor = controller_utc_anchor()?;
        let tick_anchor = clock::message_tick_anchor().map_err(controller_error)?;
        let reopened = boundary(origin, resume_anchor.qpc, epoch)?;
        let facts = &mut *self.facts;
        if lifecycle.closing() || facts.status.phase != SessionPhase::Paused || facts.bounds.closed != Some(finished) {
            return Ok(false);
        }
        // A request can arrive after this pass chose a plain Resume.
        if selected.is_none() && facts.source.changing() {
            return Ok(false);
        }
        if selected.as_ref().is_some_and(|source| !source.pending(facts)) {
            return Ok(false);
        }
        let frames = frames_opening(lifecycle)?;
        if selected.is_some() {
            facts.pause.reasons.remove(&PauseReason::ElevationTransition);
            #[cfg(feature = "dev-log")]
            devlog!("pause_change", "handoff reopened={reopened:?} current={:?}", facts.pause.reasons);
        }
        if facts.pause.prefix.reasons.contains(&PauseReason::ElevationTransition) {
            let reason = pause_blind_reason(&facts.pause.prefix.reasons);
            push_source_blind(facts, SourceBlindInterval {
                epoch: finished.epoch, start_t_us: finished.time, before_t_us: reopened.time, reason,
            });
        }
        facts.bounds.opened = Some(reopened);
        let change = select_source(facts, epoch, selected);
        facts.bounds.closed = None;
        facts.bounds.closing_tick_anchor = None;
        facts.status.phase = SessionPhase::Recording;
        facts.pause.suspend = SuspendBound::default();
        facts.clock.utc_anchors.push(ClockAnchor { admission_epoch: epoch, sample: resume_anchor });
        facts.clock.tick_anchor = Some(tick_anchor);
        lifecycle.publish_correction_limits(facts);
        publish_epoch(lifecycle, reopened, facts.source.elevated_epoch, None);
        frames.send(super::super::video::FramesAdmission::Recording(reopened));
        lifecycle.pipeline_notify().publish_boundaries(super::super::pipeline::Boundaries {
            cancelled_preparation: Some(epoch), source_change: Some(change),
            input_opening: Some(super::super::pipeline::InputOpening { boundary: reopened, elevated: facts.source.elevated_epoch == Some(reopened.epoch), tick_anchor: Some(tick_anchor) }),
            drain_limits: Some(facts.drain_limits()),
            resumed_reasons: Some((finished, facts.pause.prefix.reasons.iter().copied().collect())),
            reopened: Some((finished, reopened)), ..Default::default()
        });
        devlog!("session", "phase Paused -> Recording finished={finished:?} opened={reopened:?}");
        Ok(true)
    }
}

/// `Starting | Recording | Paused` → `Stopping`: close admission at the Stop
/// boundary and bound finalization by the Stop budget.
pub(super) fn stop(lifecycle: &Lifecycle, facts: &mut Facts, environment: &super::environment::Notifications) -> Result<(), CaptureError> {
    lifecycle.apply_session_end_deadlines(facts);
    if facts.status.phase == SessionPhase::Stopping {
        return Ok(());
    }
    let was_recording = facts.status.phase == SessionPhase::Recording;
    let now = Instant::now();
    keep_earlier(&mut facts.stop_deadline, now + STOP_BUDGET);
    keep_earlier(&mut facts.segment_deadline, now + STOP_BUDGET);
    facts.status.phase = SessionPhase::Stopping;
    if facts.bounds.origin.get().copied().is_none() { clear_source_status(facts); }
    facts.source.cancel_preparation(lifecycle);
    facts.status.countdown_seconds = None;
    let sampled = (|| {
        if let (Some(origin), Some(opened)) = (facts.bounds.origin.get().copied(), facts.bounds.opened) {
            let cutoff = match lifecycle.environment.session_end.get() {
                Some(end) => end.cutoff.clone().map_err(CaptureError::from),
                None => controller_qpc(),
            };
            // Stop can overtake track_environment, including during an existing pause.
            let pending = environment.pending_stop_limits(&mut facts.pause.suspend.cleanup);
            let cutoff = cutoff?;
            let stopped = boundary(origin, cutoff, opened.epoch)?;
            facts.bounds.stop = Some(stopped);
            if was_recording {
                let at = super::environment::stop_admission_qpc(pending, opened.qpc, cutoff);
                let admission = boundary(origin, at, opened.epoch)?;
                facts.close_source_interval(admission);
                publish_epoch(lifecycle, opened, facts.source.elevated_epoch, Some(admission.time));
                facts.pause.prefix.input = None;
            } else if let Some(closed) = facts.bounds.closed
                && facts.pause.prefix.reasons.contains(&PauseReason::ElevationTransition)
            {
                let reason = pause_blind_reason(&facts.pause.prefix.reasons);
                push_source_blind(facts, SourceBlindInterval {
                    epoch: closed.epoch, start_t_us: closed.time, before_t_us: stopped.time, reason,
                });
            }
            facts.clock.utc_anchors.push(ClockAnchor { admission_epoch: stopped.epoch, sample: controller_utc_anchor()? });
        }
        Ok::<(), CaptureError>(())
    })();
    if let Err(error) = &sampled {
        facts.clock.failed = true;
        facts.record_fault(FaultReport::attempt(error));
    }
    lifecycle.publish_correction_limits(facts);
    if let (Some(frames), Some(opened)) = (lifecycle.frames_opening.get(), facts.bounds.opened) {
        frames.send(super::super::video::FramesAdmission::Stopped(opened, facts.drain_limits()));
    }
    lifecycle.pipeline_notify().publish_boundaries(super::super::pipeline::Boundaries {
        cutoff: facts.bounds.closed.zip(facts.bounds.opened).map(|(cut, boundary)|
            (cut, super::super::pipeline::InputOpening { boundary, elevated: facts.source.elevated_epoch == Some(boundary.epoch), tick_anchor: facts.bounds.closing_tick_anchor })),
        drain_limits: Some(facts.drain_limits()),
        stop_receipt: facts.bounds.stop, stopped: Some(facts.clock.failed), ..Default::default()
    });
    #[cfg(feature = "dev-log")]
    devlog!("stop", "phase=admission_closed request={:?} qpc={:?} sampled={} stop={:?} closed={:?}",
        lifecycle.stop_request.get(), clock::qpc().ok(), sampled.is_ok(), facts.bounds.stop, facts.bounds.closed);
    devlog!("session", "phase -> Stopping was_recording={was_recording} stop={:?} closed={:?} sampled={}",
        facts.bounds.stop, facts.bounds.closed, sampled.is_ok());
    lifecycle.close_startup_checks();
    sampled
}

fn publish_epoch(lifecycle: &Lifecycle, opening: AdmissionBoundary, elevated: Option<AdmissionEpoch>,
    end: Option<crate::protocol::SessionTimeUs>) {
    if let Some(send) = lifecycle.fixture_opening.get() {
        // The latest boundary may supersede an unread Start. Its clock
        // already belongs to this attempt and survives every transition.
        send.send(end.is_none().then_some(opening));
    }
    if let Some(events) = lifecycle.repair_epochs.get() {
        use crate::package::metadata::SelectedSourceKind;
        let source = if elevated == Some(opening.epoch) { SelectedSourceKind::Elevated } else { SelectedSourceKind::Ordinary };
        events.send(super::super::live_repair::Epoch { epoch: opening.epoch, start: opening.time, source, end });
    }
}

/// Resolve the destination before changing lifecycle state. The accepted
/// transition queues its boundary before waking producers.
fn frames_opening(lifecycle: &Lifecycle) -> Result<&FramesOpening, CaptureError> {
    lifecycle.frames_opening.get().ok_or_else(|| CaptureError::owned(
        FailureComponent::Journal, "Open the frames journal epoch", None,
        "The frames merge owner is unavailable.".into()))
}

/// Sample a message tick anchor every second and a UTC anchor every minute
/// while admission is open or paused.
pub(super) fn sample_anchors(lifecycle: &Lifecycle, facts: &mut Facts) -> Result<(), CaptureError> {
    if !matches!(facts.status.phase, SessionPhase::Recording | SessionPhase::Paused) {
        return Ok(());
    }
    let (Some(origin), Some(opened)) = (facts.bounds.origin.get().copied(), facts.bounds.opened) else {
        return Ok(());
    };
    let now = controller_qpc()?;
    let ticks_per_second = i128::from(origin.qpc_frequency.0.get());
    if facts.clock.tick_anchor.is_none_or(|anchor| {
        now.ticks_since(anchor.qpc) >= ticks_per_second
    }) {
        facts.clock.tick_anchor = Some(clock::message_tick_anchor().map_err(controller_error)?);
        if facts.status.phase == SessionPhase::Recording {
            lifecycle.pipeline_notify().publish_input_boundary(super::super::pipeline::Boundaries {
                input_opening: Some(super::super::pipeline::InputOpening { boundary: opened, elevated: facts.source.elevated_epoch == Some(opened.epoch), tick_anchor: facts.clock.tick_anchor }), ..Default::default()
            });
        }
    }
    if facts.clock.utc_anchors.last().is_none_or(|anchor| {
        now.ticks_since(anchor.sample.qpc) >= ticks_per_second * i128::from(UTC_INTERVAL_SECONDS)
    }) {
        facts.clock.utc_anchors.push(ClockAnchor { admission_epoch: opened.epoch, sample: controller_utc_anchor()? });
    }
    Ok(())
}

fn boundary(origin: ClockOrigin, qpc: QpcTick, epoch: AdmissionEpoch) -> Result<AdmissionBoundary, CaptureError> {
    Ok(AdmissionBoundary { epoch, qpc, time: origin.time(qpc).map_err(timing_error)? })
}

fn timing_error(error: ClockRangeError) -> CaptureError {
    CaptureError::owned(FailureComponent::Controller, "Convert the session timestamp", None, error.to_string())
}

#[cfg(test)]
#[test]
fn fixture_save_admission_follows_the_published_epoch_while_facts_are_locked() {
    use crate::{capture::save::{FixtureSave, FixtureSaveError, SaveKind}, config::ExecutableIdentity,
        protocol::{QpcFrequency, SaveId}};
    use super::{lifecycle::Control, MAX_FIXTURE_SAVES};
    let worker = super::worker::WorkerSession::still_fixture(std::env::temp_dir());
    let lifecycle = worker.lifecycle.clone();
    let (send, receive) = super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    assert!(lifecycle.fixture_opening.set(send).is_ok());
    let control = Control { lifecycle: lifecycle.clone(), commands: super::super::pipeline::channel::channel(Default::default()).0,
        wake: std::sync::Arc::new(screen_fix_native_observation::wake::WakeEvent::new(false).unwrap()), fixture_openings: receive.into(),
        opening: Default::default(), next_save: Default::default() };
    let signal = FixtureSave { kind: SaveKind::Final, executable: ExecutableIdentity::new("fixture.exe").unwrap(), affected_monitors: None };
    let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: crate::protocol::SessionTimeUs(0) };
    let clock = ClockOrigin { origin_qpc: opening.qpc, qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN) };
    let _guard = lifecycle.lock();
    assert!(matches!(control.confirm_fixture_save(signal.clone()), Err(FixtureSaveError::AdmissionClosed)));
    lifecycle.origin.set(clock).unwrap();
    publish_epoch(&lifecycle, opening, None, None);
    for _ in 0..MAX_FIXTURE_SAVES { assert!(control.confirm_fixture_save(signal.clone()).is_ok()); }
    assert!(matches!(control.confirm_fixture_save(signal.clone()), Err(FixtureSaveError::Busy)));
    for index in 1..=MAX_FIXTURE_SAVES {
        let notice = lifecycle.fixture_saves.0.pop().unwrap();
        assert_eq!((notice.id, notice.receipt.boundary), (SaveId(index as u64), opening));
    }
    let pending = control.confirm_fixture_save(signal.clone()).unwrap();
    publish_epoch(&lifecycle, opening, None, Some(opening.time));
    worker.reject_pending_fixture_saves();
    assert!(matches!(pending.try_recv(), Ok(Err(FixtureSaveError::AdmissionClosed))));
    assert!(matches!(control.confirm_fixture_save(signal.clone()), Err(FixtureSaveError::AdmissionClosed)));
    let next = AdmissionBoundary { epoch: AdmissionEpoch(2), ..opening };
    publish_epoch(&lifecycle, next, None, None);
    let resumed = control.confirm_fixture_save(signal.clone()).unwrap();
    let notice = lifecycle.fixture_saves.0.pop().unwrap();
    assert_eq!((notice.id, notice.receipt.boundary), (SaveId(MAX_FIXTURE_SAVES as u64 + 2), next));
    assert_eq!(notice.receipt.clock, clock);
    notice.finish(Ok(SaveId(MAX_FIXTURE_SAVES as u64 + 2)));
    assert!(matches!(resumed.try_recv(), Ok(Ok(_))));
    // The routing error must reach this caller unchanged, even as the notice is dropped.
    let partial = control.confirm_fixture_save(signal.clone()).unwrap();
    let notice = worker.take_fixture_saves().next().unwrap();
    let error = FixtureSaveError::PartiallyRouted { id: notice.id, admitted: 1 };
    notice.finish(Err(error));
    assert_eq!(partial.try_recv(), Ok(Err(error)));
    assert_eq!(partial.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
    let pending = control.confirm_fixture_save(signal.clone()).unwrap();
    worker.close_fixture_saves();
    assert!(matches!(pending.try_recv(), Ok(Err(FixtureSaveError::AdmissionClosed))));
    assert!(matches!(control.confirm_fixture_save(signal), Err(FixtureSaveError::AdmissionClosed)));
}

#[cfg(test)]
#[test]
fn first_fixture_save_after_unread_resume_uses_start_clock() {
    use crate::{capture::save::{FixtureSave, FixtureSaveError, SaveKind}, config::ExecutableIdentity, protocol::QpcFrequency};
    let worker = super::worker::WorkerSession::still_fixture(std::env::temp_dir());
    let lifecycle = worker.lifecycle.clone();
    let (send, receive) = super::super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    assert!(lifecycle.fixture_opening.set(send).is_ok());
    let control = super::lifecycle::Control { lifecycle: lifecycle.clone(),
        commands: super::super::pipeline::channel::channel(Default::default()).0,
        wake: std::sync::Arc::new(screen_fix_native_observation::wake::WakeEvent::new(false).unwrap()), fixture_openings: receive.into(),
        opening: Default::default(), next_save: Default::default() };
    let clock = ClockOrigin { origin_qpc: QpcTick(1), qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN) };
    let first = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: clock.origin_qpc, time: crate::protocol::SessionTimeUs(0) };
    let next = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(2), time: clock.time(QpcTick(2)).unwrap() };
    lifecycle.origin.set(clock).unwrap();
    publish_epoch(&lifecycle, first, None, None);
    publish_epoch(&lifecycle, first, None, Some(first.time));
    publish_epoch(&lifecycle, next, None, None);
    let signal = FixtureSave { kind: SaveKind::Final, executable: ExecutableIdentity::new("fixture.exe").unwrap(), affected_monitors: None };
    let pending = control.confirm_fixture_save(signal).unwrap();
    let notice = lifecycle.fixture_saves.0.pop().unwrap();
    assert_eq!((notice.receipt.clock, notice.receipt.boundary), (clock, next));
    assert!(lifecycle.fixture_saves.0.pop().is_err());
    // Closing the inbox cannot resolve a request already taken by the input owner.
    worker.close_fixture_saves();
    assert_eq!(pending.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    drop(notice);
    assert_eq!(pending.try_recv(), Ok(Err(FixtureSaveError::AdmissionClosed)));
    assert_eq!(pending.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
}

#[cfg(test)]
#[test]
fn ui_pause_uses_the_latest_published_phase() {
    use crate::session::{CommandError, SessionCommand, SessionHandle, SessionStatus};
    use super::super::pipeline::channel::{channel, channel_with_capacity};
    use super::lifecycle::Control;

    let lifecycle = std::sync::Arc::new(Lifecycle::new([0; 4]));
    let (commands, mut incoming) = channel(Default::default());
    let control = Control { lifecycle: lifecycle.clone(), commands, wake: std::sync::Arc::new(screen_fix_native_observation::wake::WakeEvent::new(false).unwrap()),
        fixture_openings: channel_with_capacity(Default::default(), 1).1.into(),
        opening: Default::default(), next_save: Default::default() };
    let (status, ui_status) = channel_with_capacity(Default::default(), 1);
    let handle = SessionHandle::new(std::sync::mpsc::channel().1, control, ui_status);
    let (publish, started) = std::sync::mpsc::sync_channel(1);
    let start = super::super::hotkeys::StartResult::new(started);
    assert!(publish.send(Ok(handle)).is_ok());
    let indicator = start.observe().unwrap();
    let handle = start.take().unwrap().unwrap();
    assert!(std::rc::Rc::ptr_eq(&indicator, &handle));
    assert!(start.observe().is_none());
    drop(indicator);
    let pause = SessionCommand::Pause(PauseReason::User);
    let _guard = lifecycle.lock();
    for phase in [SessionPhase::Starting, SessionPhase::Recording, SessionPhase::Paused, SessionPhase::Stopping] {
        status.send(SessionStatus { phase, ..Default::default() });
        if matches!(phase, SessionPhase::Recording | SessionPhase::Paused) {
            assert!(handle.submit(pause).is_ok());
            assert_eq!(incoming.try_recv().unwrap(), pause);
        } else {
            assert!(matches!(handle.submit(pause), Err(CommandError::PauseUnavailable)));
            assert!(incoming.try_recv().is_err());
        }
        assert_eq!(handle.status().unwrap().phase, phase);
    }
    drop(incoming);
    assert_eq!(handle.submit(SessionCommand::Resume(PauseReason::User)), Err(CommandError::ControllerUnavailable));
    assert!(!lifecycle.stop_requested());
    assert_eq!(handle.submit(SessionCommand::Stop), Ok(()));
    assert!(lifecycle.stop_requested());
}

#[cfg(test)]
#[test]
fn user_command_turn_keeps_every_fifo_survivor_in_order() {
    use super::super::pipeline::channel::{channel, CAPACITY};
    use crate::session::SessionCommand;
    let (send, mut incoming) = channel(Default::default());
    let pause = SessionCommand::Pause(PauseReason::User);
    let resume = SessionCommand::Resume(PauseReason::User);
    let expected: Vec<_> = (0..CAPACITY).map(|i| if i % 3 == 0 { resume } else { pause }).collect();
    send.send(pause);
    for &command in &expected { send.send(command); }
    let mut turn = super::take_user_commands(&mut incoming);
    assert_eq!(turn.next(), Some(expected[0]));
    send.send(resume);
    assert_eq!(turn.collect::<Vec<_>>(), expected[1..]);
    assert_eq!(incoming.try_recv(), Ok(resume));
    assert_eq!(incoming.depth(), 0);
    #[cfg(feature = "dev-log")]
    assert_eq!(incoming.counts().evicted, 1);
    assert!(incoming.is_empty());
}

#[cfg(test)]
#[test]
fn interrupted_command_turn_leaves_unread_commands_in_the_fifo() {
    use super::super::pipeline::channel::channel;
    use crate::session::SessionCommand;
    let (send, mut incoming) = channel(Default::default());
    let pause = SessionCommand::Pause(PauseReason::User);
    let resume = SessionCommand::Resume(PauseReason::User);
    send.send(pause);
    send.send(resume);
    assert_eq!(super::take_user_commands(&mut incoming).next(), Some(pause));
    assert_eq!(incoming.try_recv(), Ok(resume));
}

#[cfg(test)]
#[test]
fn monitor_startup_releases_ready_owners_in_configuration_order() {
    use std::sync::mpsc::sync_channel;
    for (stop, disconnect) in [(false, false), (true, false), (false, true)] {
        let (first, a) = sync_channel(1);
        let (second, b) = sync_channel(1);
        let (release, admitted) = sync_channel(1);
        let mut startup = super::MonitorStartup { inputs: vec![(a, None), (b, None)], release: Some(release) };
        second.send(2).unwrap();
        startup.poll(false);
        assert!(admitted.try_recv().is_err());
        if disconnect { drop(first); } else if !stop { first.send(1).unwrap(); }
        startup.poll(stop);
        assert_eq!(admitted.try_recv().unwrap(), if stop || disconnect { vec![2] } else { vec![1, 2] });
    }
}

#[cfg(test)]
#[test]
fn controller_publishes_only_the_current_input_completion_to_both_owners() {
    use crate::protocol::{AdmissionEpoch, MonitorId, QpcTick, SessionTimeUs};
    use crate::session::AdmissionBoundary;
    let pipeline = std::sync::Arc::new(super::super::pipeline::Pipeline::new([MonitorId(1)].into_iter()));
    let notify = pipeline.notifier();
    let mut capture = notify.connect_capture_prefix(MonitorId(1)).unwrap();
    let mut video = notify.connect_video_prefix(MonitorId(1)).unwrap();
    let old = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(1) };
    let cut = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(20), time: SessionTimeUs(2) };
    let mut facts = super::Facts::default();
    facts.bounds.closed = Some(cut);
    facts.accept_input_prefix(old, &notify);
    for prefix in [&mut video, &mut capture] {
        assert_eq!(prefix.processed_boundary(), None);
    }
    facts.accept_input_prefix(cut, &notify);
    assert_eq!(facts.pause.prefix.input, Some(cut));
    for prefix in [&mut video, &mut capture] {
        assert_eq!(prefix.processed_boundary(), Some(cut));
    }
}
