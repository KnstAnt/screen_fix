//! Capture source selection: the elevated source's dispatch and activity
//! proofs, the source facts the workers report, and the selection the
//! controller makes at each opening boundary.

use std::sync::{Arc, Weak};

use crate::devlog::devlog;

use screen_fix_protocol::ipc::{FocusAtReceipt, InputRegistration, elevated::{VisitBinding, runtime::{HeldReadiness, IdentityClaim}}};

use crate::{
    CaptureError,
    package::metadata::{
        ElevatedSourceEvidence, SelectedSourceInterval, SelectedSourceKind, SourceBlindInterval, SourceEvidence,
        SourceRegistration, SourceTail, StandardSourceEvidence, UncertifiedInputTail,
    },
    platform::windows::preflight::ForegroundApproval,
    protocol::{AdmissionEpoch, QpcTick, SessionTimeUs, SourceFailureReason},
    session::{PauseReason, SessionPhase, SourceFailure, SourceStage, SourceStatus, fault::FaultReport},
    util::{keep_earlier, push_bounded},
};

use super::{facts::Facts, failure, lifecycle::Lifecycle, worker::WorkerSession};

const MAX_SOURCE_TRACE: usize = 4096;

#[derive(Clone)]
pub(in crate::platform::windows) struct SourcePreparation {
    pub(in crate::platform::windows) epoch: AdmissionEpoch,
    pub(in crate::platform::windows) startup: Option<ForegroundApproval>,
    // Only the controller owns the preparation. Input receives a weak
    // reference with the boundary. Activation retains only the FIFO sender.
    pub(in crate::platform::windows) pending: Weak<SourceChange>,
}

/// Input uses the same endpoint through preparation and activation.
/// A replacement epoch disconnects the old receiver.
#[derive(Clone)]
pub(in crate::platform::windows) struct SourceChange {
    pub(in crate::platform::windows) epoch: AdmissionEpoch,
    pub(super) send: super::super::pipeline::channel::Sender<()>,
}

impl SourceChange {
    pub(in crate::platform::windows) fn live(&self, epoch: AdmissionEpoch) -> bool {
        self.epoch == epoch && !self.send.is_closed()
    }

    pub(in crate::platform::windows) fn request_once(
        slot: &mut Option<Self>, session: &WorkerSession, epoch: AdmissionEpoch,
    ) {
        if let Some(change) = slot.take_if(|change| change.epoch == epoch) {
            change.send.send(());
            change.send.close();
            session.wake();
        }
    }
}

pub(in crate::platform::windows) struct SourceDispatch {
    lifecycle: Weak<Lifecycle>,
    phase: SourcePreparation,
    target: IdentityClaim,
}

impl SourceDispatch {
    pub(in crate::platform::windows) fn target(&self) -> &IdentityClaim { &self.target }

    pub(in crate::platform::windows) fn epoch(&self) -> AdmissionEpoch { self.phase.epoch }

    pub(in crate::platform::windows) fn stopped(&self) -> bool {
        self.lifecycle.upgrade().is_none_or(|lifecycle| lifecycle.closing())
    }

    pub(in crate::platform::windows) fn check(&self) -> screen_fix_elevated::Result<()> {
        if self.stopped() || !self.phase.current()
            || self.phase.startup.as_ref().is_some_and(|opening| opening.elevated() != Some(&self.target))
        {
            return Err(screen_fix_elevated::Failure::Cancelled);
        }
        Ok(())
    }
}

impl SourcePreparation {
    pub(in crate::platform::windows) fn current(&self) -> bool {
        self.pending.upgrade().is_some_and(|change| change.live(self.epoch))
    }
}

#[derive(Clone)]
pub(in crate::platform::windows) struct ActiveSourceProof {
    change: SourceChange,
    lifecycle: Weak<Lifecycle>,
    epoch: AdmissionEpoch,
}

impl ActiveSourceProof {
    pub(in crate::platform::windows) fn current(&self) -> bool {
        let Some(lifecycle) = self.lifecycle.upgrade() else { return false; };
        !lifecycle.closing() && self.change.live(self.epoch)
    }
}

fn source_active(facts: &Facts, epoch: AdmissionEpoch) -> bool {
    source_epoch_active(facts, epoch) && facts.source.elevated_epoch == Some(epoch)
}

fn source_epoch_active(facts: &Facts, epoch: AdmissionEpoch) -> bool {
    facts.status.phase == SessionPhase::Recording && !facts.clock.failed && !facts.source.changing()
        && facts.pause.reasons.is_empty()
        && facts.bounds.opened.is_some_and(|opened| opened.epoch == epoch)
}

fn source_preparation_current(facts: &Facts, epoch: AdmissionEpoch) -> bool {
    matches!(facts.status.phase, SessionPhase::Starting | SessionPhase::Paused)
        && (facts.status.phase != SessionPhase::Paused || facts.bounds.closed.is_some())
        && facts.pause.reasons.iter().all(|reason| *reason == PauseReason::ElevationTransition)
        && facts.source.preparation.as_ref().is_some_and(|pending| pending.epoch == epoch)
        && !facts.source.change_pending()
}

pub(super) struct SelectedSource {
    pub(super) epoch: AdmissionEpoch,
    pub(super) approval: ForegroundApproval,
    focus: Option<FocusAtReceipt>,
}

impl SelectedSource {
    pub(super) fn pending(&self, facts: &Facts) -> bool {
        source_preparation_current(facts, self.epoch) && facts.source.evidence.failure.is_none()
    }

    pub(super) fn apply(self, lifecycle: &Lifecycle, facts: &mut Facts) {
        if !lifecycle.closing() && self.pending(facts) {
            facts.source.ready = Some(self);
        }
    }

    pub(super) fn current(&self) -> bool {
        self.approval.still_current()
            && self.focus.is_none_or(|focus| self.approval.focus_current(focus))
    }
}

pub(super) struct SelectedInterval {
    visit: Option<VisitBinding>,
    evidence: SelectedSourceInterval,
    cutoff: Option<SessionTimeUs>,
}

impl SelectedInterval {
    fn new(epoch: AdmissionEpoch, visit: Option<VisitBinding>, start: SessionTimeUs, before: SessionTimeUs) -> Self {
        Self { visit, cutoff: None, evidence: SelectedSourceInterval {
            source: if visit.is_some() { SelectedSourceKind::Elevated } else { SelectedSourceKind::Ordinary },
            epoch, source_generation: visit.map(|binding| binding.source_generation),
            start_t_us: start, before_t_us: before,
        } }
    }

    fn extend(&mut self, before: SessionTimeUs) {
        let before = self.cutoff.map_or(before, |cutoff| before.min(cutoff));
        self.evidence.before_t_us = self.evidence.before_t_us.max(before);
    }

    pub(super) fn apply(self, facts: &mut Facts) {
        let row = self.evidence;
        facts.record_source_coverage(row.epoch, self.visit, row.start_t_us, row.before_t_us);
    }

    fn restrict(&mut self, before: SessionTimeUs) {
        keep_earlier(&mut self.cutoff, before);
        self.evidence.before_t_us = self.evidence.before_t_us.min(before);
    }
}

/// Owned by Input for the duration of one opening. Restriction callbacks
/// borrow this same local history, including during the final collector drain.
#[derive(Default)]
pub(in crate::platform::windows) struct VisitCoverage {
    rows: std::cell::RefCell<Vec<SelectedInterval>>,
    // The exported trace may be truncated and is transferred at each pause.
    // Keep only time bounds here, never a copy of the input or its payload.
    input: std::cell::RefCell<Vec<DeliveredInput>>,
    delivered: Option<AdmissionEpoch>,
    truncated: bool,
}

struct DeliveredInput {
    visit: VisitBinding,
    start: QpcTick,
    end: QpcTick,
    cut: Option<QpcTick>,
    focus_cut: Option<QpcTick>,
}

impl VisitCoverage {
    pub(in crate::platform::windows) fn delivered_input(&mut self, visit: VisitBinding, start: QpcTick, end: QpcTick) {
        if start >= end { return; }
        let history = self.input.get_mut();
        if let Some(last) = history.last_mut() {
            if last.visit == visit {
                last.end = last.end.max(end);
                return;
            }
            // The new opening owns its first tick even if the old proof extended past it.
            last.end = last.end.min(start);
        }
        history.push(DeliveredInput { visit, start, end, cut: None, focus_cut: None });
    }

    pub(in crate::platform::windows) fn restrict_input(&self, visit: VisitBinding, before: QpcTick) {
        if let Some(span) = self.input.borrow_mut().iter_mut().rev().find(|span| span.visit == visit) {
            keep_earlier(&mut span.cut, before);
        }
    }

    pub(in crate::platform::windows) fn restrict_focus_input(&self, visit: VisitBinding, before: QpcTick) {
        if let Some(span) = self.input.borrow_mut().iter_mut().rev().find(|span| span.visit == visit) {
            keep_earlier(&mut span.focus_cut, before);
        }
    }

    pub(in crate::platform::windows) fn take_input_cuts(&mut self, clock: crate::protocol::ClockOrigin)
        -> Result<Vec<crate::package::journal::InputRange>, crate::protocol::ClockRangeError>
    {
        let cuts = self.input_cuts(clock)?;
        self.input.get_mut().clear();
        Ok(cuts)
    }

    pub(in crate::platform::windows) fn input_cuts(&self, clock: crate::protocol::ClockOrigin)
        -> Result<Vec<crate::package::journal::InputRange>, crate::protocol::ClockRangeError>
    {
        let mut cuts = Vec::new();
        for span in self.input.borrow().iter() {
            for (bound, keys_only) in [(span.cut, false), (span.focus_cut, true)] {
                let Some(cut) = bound else { continue };
                if keys_only && span.cut.is_some_and(|full| full <= cut) { continue; }
                let first = cut.max(span.start);
                if first >= span.end { continue; }
                // Each stored receipt k covers [k,k+1) us. Include the bucket
                // of the last covered tick, not the bucket of the exclusive end.
                let last = clock.time(QpcTick(span.end.0 - 1))?;
                let end = last.0.checked_add(1).ok_or(crate::protocol::ClockRangeError::OutOfRange)?;
                cuts.push(crate::package::journal::InputRange {
                    keys_only, epoch: span.visit.epoch, start: clock.time(first)?, end: SessionTimeUs(end),
                });
            }
        }
        Ok(cuts)
    }

    pub(in crate::platform::windows) fn record(&mut self, visit: VisitBinding, start: SessionTimeUs, before: SessionTimeUs) {
        if start >= before { return; }
        let rows = self.rows.get_mut();
        if let Some(row) = rows.last_mut().filter(|row| row.visit == Some(visit)) {
            row.extend(before);
        } else if !push_bounded(rows, SelectedInterval::new(visit.epoch, Some(visit), start, before), MAX_SOURCE_TRACE) {
            self.truncated = true;
        }
    }

    pub(in crate::platform::windows) fn restrict(&self, session: &WorkerSession, visit: VisitBinding, before: SessionTimeUs) {
        if self.delivered.is_some_and(|epoch| visit.epoch.0 <= epoch.0) {
            session.send_update(super::ControllerUpdates {
                visit_cuts: vec![VisitCut { visit, before }], ..Default::default()
            });
            return;
        }
        if let Some(row) = self.rows.borrow_mut().iter_mut().rev().find(|row| row.visit == Some(visit)) {
            row.restrict(before);
        }
    }

    pub(in crate::platform::windows) fn finish(
        &mut self, session: &WorkerSession, closed: Option<crate::session::AdmissionBoundary>,
    ) -> Option<SessionTimeUs> {
        let mut rows = std::mem::take(self.rows.get_mut());
        if rows.is_empty() && !self.truncated { return None; }
        if let Some(boundary) = closed {
            self.delivered = Some(boundary.epoch);
            rows.retain_mut(|row| {
                row.restrict(boundary.time);
                row.evidence.epoch == boundary.epoch
            });
        }
        let last = rows.iter().rev().find(|row| row.evidence.start_t_us < row.evidence.before_t_us)
            .map(|row| row.evidence.before_t_us);
        session.send_update(super::ControllerUpdates {
            visits: rows,
            milestones: std::mem::take(&mut self.truncated).then(|| SourceEvidence { truncated: true, ..Default::default() }),
            ..Default::default()
        });
        last
    }
}

pub(super) struct VisitCut {
    visit: VisitBinding,
    before: SessionTimeUs,
}

impl VisitCut {
    pub(super) fn apply(self, facts: &mut Facts) {
        if let Some(row) = facts.source.intervals.iter_mut().rev().find(|row| row.visit == Some(self.visit)) {
            row.restrict(self.before);
        }
    }
}

pub(super) struct OrdinaryCoverage {
    epoch: AdmissionEpoch,
    start: SessionTimeUs,
    before: SessionTimeUs,
}

impl OrdinaryCoverage {
    pub(super) fn merge(&mut self, other: Self) {
        if other.epoch.0 > self.epoch.0 {
            *self = other;
        } else if other.epoch == self.epoch {
            self.start = self.start.min(other.start);
            self.before = self.before.max(other.before);
        }
    }

    pub(super) fn apply(self, facts: &mut Facts) {
        facts.record_source_coverage(self.epoch, None, self.start, self.before);
    }
}

impl Facts {
    fn record_source_coverage(
        &mut self, epoch: AdmissionEpoch, visit: Option<VisitBinding>, start: SessionTimeUs, before: SessionTimeUs,
    ) {
        if self.bounds.opened.is_none_or(|open| open.epoch != epoch) { return; }
        let before = self.bounds.closed.filter(|closed| closed.epoch == epoch)
            .map_or(before, |closed| before.min(closed.time));
        if start >= before { return; }
        let source = &mut self.source;
        if let Some(interval) = source.intervals.last_mut()
            && interval.evidence.epoch == epoch && interval.visit == visit
        {
            interval.extend(before);
        } else if !push_bounded(&mut source.intervals, SelectedInterval::new(epoch, visit, start, before), MAX_SOURCE_TRACE) {
            source.evidence.truncated = true;
        }
    }


    pub(super) fn receive_source_history(&mut self, history: SourceEvidence) {
        // Coverage must end at the first uncertified sample even when the
        // diagnostic trace is full. Never shorten a later opening.
        for item in &history.uncertified_tails {
            if let Some(interval) = self.source.intervals.iter_mut().rev()
                .take_while(|row| row.evidence.epoch.0 >= item.epoch.0)
                .find(|row| row.evidence.epoch == item.epoch && row.visit.is_none())
            {
                interval.restrict(item.tail.first_t_us);
            }
        }
        merge_milestones(&mut self.source.evidence, history);
    }

    pub(super) fn close_source_interval(&mut self, closed: crate::session::AdmissionBoundary) {
        self.bounds.closed = Some(closed);
        self.bounds.closing_tick_anchor = self.clock.tick_anchor;
        for entry in self.source.intervals.iter_mut().rev().take_while(|entry| entry.evidence.epoch == closed.epoch) {
            entry.restrict(closed.time);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct DisplayUpdate {
    pub(super) at: std::time::Instant,
    epoch: AdmissionEpoch,
    status: SourceStatus,
}

impl DisplayUpdate {
    pub(super) fn order(self) -> (u64, bool, std::time::Instant) {
        (self.epoch.0, matches!(self.status, SourceStatus::Enhanced | SourceStatus::Activating), self.at)
    }

    pub(super) fn apply(self, facts: &mut Facts) -> bool {
        let current = match self.status {
            SourceStatus::Enhanced | SourceStatus::Activating => source_active(facts, self.epoch),
            _ => source_preparation_current(facts, self.epoch),
        };
        if current && facts.source.evidence.failure.is_none() {
            facts.status.source = self.status;
            return true;
        }
        false
    }
}

/// Merge the recorder-side milestones which go to status diagnostics and the manifest.
pub(super) fn merge_milestones(target: &mut SourceEvidence, incoming: SourceEvidence) {
    target.truncated |= incoming.truncated;
    target.cleanup_failure = target.cleanup_failure.or(incoming.cleanup_failure);
    for tail in incoming.uncertified_tails {
        if !push_bounded(&mut target.uncertified_tails, tail, MAX_SOURCE_TRACE) {
            target.truncated = true;
            break;
        }
    }
    for interval in incoming.blind {
        append_blind(target, interval);
    }
    if let Some(update) = incoming.standard {
        let current = target.standard.get_or_insert_with(Default::default);
        current.launched |= update.launched;
        current.registration_reported |= update.registration_reported;
        current.required_registration_ready |= update.required_registration_ready;
        current.stopped |= update.stopped;
        current.blind_reason = current.blind_reason.or(update.blind_reason);
        current.inactive_transport_failure = current.inactive_transport_failure.or(update.inactive_transport_failure);
    }
    if let Some(update) = incoming.elevated {
        let current = target.elevated.get_or_insert_with(Default::default);
        current.requested |= update.requested;
        current.consent_dispatched |= update.consent_dispatched;
        current.consent_returned |= update.consent_returned;
        current.withdrawn_launches = current.withdrawn_launches.saturating_add(update.withdrawn_launches);
        current.authenticated |= update.authenticated;
        current.configured |= update.configured;
        current.stopped |= update.stopped;
        if !update.registrations.is_empty() {
            let order = |r: &SourceRegistration| (r.epoch.0, r.observed_qpc);
            let out_of_order = current.registrations.last().zip(update.registrations.first())
                .is_some_and(|(last, next)| order(last) > order(next));
            current.registrations.extend(update.registrations);
            if out_of_order { current.registrations.sort_by_key(order); }
            target.truncated |= current.registrations.len() > MAX_SOURCE_TRACE;
            current.registrations.truncate(MAX_SOURCE_TRACE);
        }
    }
}

impl WorkerSession {
    // Standalone policy fixtures have no Input loop or boundary subscription.
    #[cfg(test)]
    pub(in crate::platform::windows) fn active_source(&self, epoch: AdmissionEpoch)
        -> impl Fn(AdmissionEpoch) -> bool + Clone + 'static + use<> {
        let weak = Arc::downgrade(&self.lifecycle);
        move |requested| {
            let Some(lifecycle) = weak.upgrade() else { return false; };
            let facts = lifecycle.lock();
            requested == epoch && !lifecycle.closing() && source_epoch_active(&facts, epoch)
                && facts.source.elevated_epoch.is_none()
        }
    }

    pub(in crate::platform::windows) fn elevated_proof(&self, change: &SourceChange) -> ActiveSourceProof {
        ActiveSourceProof {
            lifecycle: Arc::downgrade(&self.lifecycle), epoch: change.epoch, change: change.clone(),
        }
    }

    pub(in crate::platform::windows) fn source_dispatch(&self, phase: &SourcePreparation, target: &IdentityClaim) -> SourceDispatch {
        SourceDispatch { lifecycle: Arc::downgrade(&self.lifecycle), phase: phase.clone(), target: target.clone() }
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_source_change(&self, epoch: AdmissionEpoch) {
        let change = self.lifecycle.lock().source.open_change_input(epoch);
        SourceChange::request_once(&mut Some(change), self, epoch);
    }

    pub(in crate::platform::windows) fn source_ready(
        &self, epoch: AdmissionEpoch, approval: ForegroundApproval, focus: Option<FocusAtReceipt>,
    ) {
        self.send_update(super::ControllerUpdates {
            source_ready: Some(SelectedSource { epoch, approval, focus }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn source_pending(&self, epoch: AdmissionEpoch, status: SourceStatus) {
        self.send_update(super::ControllerUpdates {
            source: Some(DisplayUpdate { at: std::time::Instant::now(), epoch, status: status }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn source_enhanced(&self, epoch: AdmissionEpoch) {
        self.send_update(super::ControllerUpdates {
            source: Some(DisplayUpdate { at: std::time::Instant::now(), epoch, status: SourceStatus::Enhanced }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn update_standard_evidence(&self, update: impl FnOnce(&mut StandardSourceEvidence)) {
        let mut standard = StandardSourceEvidence::default();
        update(&mut standard);
        self.send_update(super::ControllerUpdates {
            milestones: Some(SourceEvidence { standard: Some(standard), ..Default::default() }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn update_elevated_evidence(&self, update: impl FnOnce(&mut ElevatedSourceEvidence)) {
        let mut elevated = ElevatedSourceEvidence::default();
        update(&mut elevated);
        self.send_update(super::ControllerUpdates {
            milestones: Some(SourceEvidence { elevated: Some(elevated), ..Default::default() }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn elevated_registration(
        &self, epoch: AdmissionEpoch, observed_qpc: QpcTick, registration: InputRegistration, held: HeldReadiness,
    ) {
        let registration = SourceRegistration { epoch, observed_qpc, registration, held: Some(held) };
        self.update_elevated_evidence(|evidence| evidence.registrations.push(registration));
    }

    pub(in crate::platform::windows) fn ordinary_coverage(
        &self, epoch: AdmissionEpoch, start: SessionTimeUs, before: SessionTimeUs,
    ) {
        if start >= before { return; }
        self.send_update(super::ControllerUpdates {
            ordinary: Some(OrdinaryCoverage { epoch, start, before }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn record_uncertified_tail(&self, epoch: AdmissionEpoch, tail: UncertifiedInputTail) {
        self.send_update(super::ControllerUpdates {
            milestones: Some(SourceEvidence {
                uncertified_tails: vec![SourceTail { epoch, tail }], ..Default::default()
            }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn record_source_blind(&self, interval: SourceBlindInterval) {
        if interval.start_t_us >= interval.before_t_us { return; }
        self.send_update(super::ControllerUpdates {
            milestones: Some(SourceEvidence { blind: vec![interval], ..Default::default() }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn source_resynchronizing(&self, epoch: AdmissionEpoch) {
        self.send_update(super::ControllerUpdates {
            source: Some(DisplayUpdate { at: std::time::Instant::now(), epoch, status: SourceStatus::Activating }), ..Default::default()
        });
    }

    pub(in crate::platform::windows) fn fail_classified_source(&self, failure: SourceFailure) -> bool {
        self.stop_for_source_failure(failure)
    }

    pub(in crate::platform::windows) fn fail_source(&self, stage: SourceStage, failure: screen_fix_elevated::Failure) {
        self.stop_for_source_failure(SourceFailure::elevated(stage, failure, false));
    }

    /// Latch Stop for a source failure; `admitted` is set from the session clock.
    /// True when this failure set the Stop latch first.
    fn stop_for_source_failure(&self, mut failure: SourceFailure) -> bool {
        let first = self.lifecycle.latch_stop("source failure");
        failure.admitted = self.started();
        devlog!("session", "source failure: {failure:?} guidance={:?}", crate::session::source_failure_guidance(failure));
        if first || (failure.admitted && matches!(failure.stage, SourceStage::Activation | SourceStage::Capture | SourceStage::Cleanup)
            && !matches!(failure.reason, SourceFailureReason::Cancelled | SourceFailureReason::ScopeClosed))
        {
            self.report_source_failure(failure);
            self.wake();
        }
        first
    }

    pub(in crate::platform::windows) fn required_elevated_hook_failed(&self, closing: bool) {
        if closing || self.lifecycle.latch_stop("required elevated hook failed") {
            self.report_source_failure(SourceFailure {
                stage: SourceStage::Capture, reason: SourceFailureReason::RequiredHook, admitted: true, native: None, token_identity: None,
            });
            self.wake();
        }
    }

    pub(in crate::platform::windows) fn source_finalization_failed(&self, failure: screen_fix_elevated::Failure) {
        if self.started() {
            let failure = SourceFailure::elevated(SourceStage::Cleanup, failure, true);
            if !self.report_source_failure(failure) && self.source_failure() != Some(failure) {
                self.send_update(super::ControllerUpdates {
                    milestones: Some(SourceEvidence { cleanup_failure: Some(failure), ..Default::default() }),
                    ..Default::default()
                });
            }
        }
    }

    fn report_source_failure(&self, failure: SourceFailure) -> bool {
        if self.lifecycle.first_source_failure.set(failure).is_err() { return false; }
        self.report_fault(FaultReport::attempt(&CaptureError::elevated(failure)));
        true
    }

    pub(in crate::platform::windows) fn source_failure(&self) -> Option<SourceFailure> {
        self.lifecycle.first_source_failure.get().copied()
    }
}

impl SourceFailure {
    pub(in crate::platform::windows) fn elevated(stage: SourceStage, failure: screen_fix_elevated::Failure, admitted: bool) -> Self {
        use screen_fix_elevated::Failure;
        let native = match failure {
            Failure::NativeProducer(failure) => Some(failure),
            _ => None,
        };
        let token_identity = match failure {
            Failure::TokenIdentity(detail) => Some(detail),
            _ => None,
        };
        Self { stage, reason: failure.reason(), admitted, native, token_identity }
    }
}

pub(super) fn push_source_blind(facts: &mut Facts, interval: SourceBlindInterval) {
    append_blind(&mut facts.source.evidence, interval);
}

fn append_blind(evidence: &mut SourceEvidence, interval: SourceBlindInterval) {
    if interval.start_t_us >= interval.before_t_us { return; }
    if !push_bounded(&mut evidence.blind, interval, MAX_SOURCE_TRACE) {
        evidence.truncated = true;
    }
}

pub(super) fn source_evidence(facts: &Facts) -> Option<SourceEvidence> {
    let mut evidence = facts.source.evidence.clone();
    evidence.intervals.extend(facts.source.intervals.iter().map(|interval| interval.evidence)
        .filter(|interval| interval.start_t_us < interval.before_t_us));
    evidence.blind.sort_by_key(|interval| (interval.start_t_us, interval.before_t_us));
    (evidence.standard.is_some() || evidence.elevated.is_some() || evidence.failure.is_some() || !evidence.intervals.is_empty()
        || !evidence.uncertified_tails.is_empty() || !evidence.blind.is_empty() || evidence.truncated).then_some(evidence)
}

pub(super) fn clear_source_status(facts: &mut Facts) {
    if facts.source.evidence.failure.is_none() {
        facts.status.source = SourceStatus::Unselected;
    }
}

pub(super) fn receive_source_failure(lifecycle: &Lifecycle, facts: &mut Facts) {
    let Some(&failure) = lifecycle.first_source_failure.get() else { return; };
    if facts.source.evidence.failure.is_none() {
        facts.source.evidence.failure = Some(failure);
        facts.status.source = if failure.admitted {
            SourceStatus::FailedPrefix(failure)
        } else {
            SourceStatus::Unavailable(failure)
        };
    }
}

/// Hand out the next admission epoch for a source preparation, once per preparation.
pub(super) fn prepare_source(lifecycle: &Lifecycle, facts: &mut Facts) -> Result<(), CaptureError> {
    if facts.source.preparation.is_some() && facts.source.change_pending() {
        facts.source.cancel_preparation(lifecycle);
        clear_source_status(facts);
    }
    let source = &mut facts.source;
    if source.preparation.is_none() {
        source.epoch = source.epoch.checked_add(1)
            .ok_or_else(|| failure("Prepare a capture source", "The admission epoch overflowed."))?;
        let epoch = AdmissionEpoch(source.epoch);
        let change = source.open_change_input(epoch);
        let owner = Arc::new(change.clone());
        let pending = SourcePreparation {
            epoch, startup: source.startup_target.clone(), pending: Arc::downgrade(&owner),
        };
        source.preparation = Some(owner);
        lifecycle.pipeline_notify().publish_input_boundary(super::super::pipeline::Boundaries {
            source_change: Some(change), preparation: Some(Arc::new(pending)), ..Default::default()
        });
    }
    Ok(())
}

/// Select the source admitted at a new opening boundary with `epoch`.
pub(super) fn select_source(facts: &mut Facts, epoch: AdmissionEpoch, selected: Option<SelectedSource>) -> SourceChange {
    let source = &mut facts.source;
    source.epoch = epoch.0;
    source.elevated_epoch = selected.as_ref().filter(|source| source.approval.elevated().is_some()).map(|source| source.epoch);
    facts.status.source = if source.elevated_epoch.is_some() {
        SourceStatus::Activating
    } else {
        SourceStatus::Ordinary
    };
    source.startup_target = None;
    source.activate(epoch)
}

#[cfg(test)]
mod ordinary_proof_tests {
    use super::*;

    #[test]
    fn change_is_immediate_and_cannot_revoke_a_different_opening() {
        use crate::session::AdmissionBoundary;
        use crate::platform::windows::pipeline::{Boundaries, Pipeline};
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let pipeline = Arc::new(Pipeline::new([crate::protocol::MonitorId(1)].into_iter()));
        let notify = pipeline.notifier();
        let mut input = notify.connect_buffer_boundaries().unwrap();
        let mut facts = worker.lifecycle.lock();
        facts.status.phase = SessionPhase::Recording;
        let epoch = AdmissionEpoch(1);
        let next = AdmissionEpoch(2);
        let open = AdmissionBoundary { epoch, time: SessionTimeUs(0), qpc: QpcTick(0) };
        facts.bounds.opened = Some(open);
        let change = select_source(&mut facts, epoch, None);
        let mut capture = notify.connect_capture_prefix(crate::protocol::MonitorId(1)).unwrap();
        notify.publish_boundaries(Boundaries {
            source_change: Some(change),
            input_opening: Some(crate::platform::windows::pipeline::InputOpening {
                boundary: open, elevated: false, tick_anchor: None,
            }), ..Default::default()
        });
        assert_eq!(capture.capture_source(epoch), Some(SelectedSourceKind::Ordinary));
        input.refresh();
        let change = input.take_source_change().unwrap();
        let mut endpoint = Some(change.clone());
        SourceChange::request_once(&mut endpoint, &worker, next);
        assert!(endpoint.is_some());
        assert!(source_epoch_active(&facts, epoch));
        SourceChange::request_once(&mut endpoint, &worker, epoch);
        assert!(endpoint.is_none());
        SourceChange::request_once(&mut endpoint, &worker, epoch);
        assert_eq!(change.send.counts().depth, 1);
        #[cfg(feature = "dev-log")]
        assert_eq!(change.send.counts().submitted, 1);
        assert!(capture.capture_source(epoch).is_none());
        assert!(!source_epoch_active(&facts, epoch));
        assert!(facts.source.receive_change());
        assert!(capture.capture_source(epoch).is_none());
        assert!(!source_epoch_active(&facts, epoch));
        facts.bounds.opened = Some(AdmissionBoundary { epoch: next, ..open });
        let current = select_source(&mut facts, next, None);
        notify.publish_boundaries(Boundaries {
            source_change: Some(current),
            input_opening: Some(crate::platform::windows::pipeline::InputOpening {
                boundary: AdmissionBoundary { epoch: next, ..open }, elevated: true, tick_anchor: None,
            }), ..Default::default()
        });
        SourceChange::request_once(&mut Some(change), &worker, epoch);
        assert!(!facts.source.receive_change());
        assert!(source_epoch_active(&facts, next));
        assert!(capture.capture_source(epoch).is_none());
        assert_eq!(capture.capture_source(next), Some(SelectedSourceKind::Elevated));
    }

    #[test]
    fn withdrawal_rejects_ready_and_survives_the_activation_boundary() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let mut facts = worker.lifecycle.lock();
        facts.status.phase = SessionPhase::Paused;
        facts.bounds.closed = Some(crate::session::AdmissionBoundary {
            epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(10),
        });
        facts.source.epoch = 1;
        facts.pause.reasons.insert(PauseReason::ElevationTransition);
        prepare_source(&worker.lifecycle, &mut facts).unwrap();
        let initial = facts.source.preparation.as_deref().unwrap().clone();
        let phase = |facts: &Facts| SourcePreparation {
            epoch: AdmissionEpoch(facts.source.epoch), startup: None,
            pending: Arc::downgrade(facts.source.preparation.as_ref().unwrap()),
        };
        let first_dispatch = phase(&facts);
        assert!(first_dispatch.current());
        let selected = SelectedSource {
            epoch: initial.epoch, approval: ForegroundApproval::fixture_ordinary(), focus: None,
        };
        assert!(selected.pending(&facts));
        SourceChange::request_once(&mut Some(initial.clone()), &worker, initial.epoch);
        assert!(!first_dispatch.current());
        assert!(!selected.pending(&facts));
        selected.apply(&worker.lifecycle, &mut facts);
        assert!(facts.source.ready.is_none());
        prepare_source(&worker.lifecycle, &mut facts).unwrap();
        let next = facts.source.preparation.as_deref().unwrap().clone();
        assert_ne!(next.epoch, initial.epoch);
        SourceChange::request_once(&mut Some(initial.clone()), &worker, initial.epoch);
        assert!(source_preparation_current(&facts, next.epoch));
        // A withdrawal racing the commit must still reach the newly open epoch.
        let next_dispatch = phase(&facts);
        assert!(next_dispatch.current());
        let active = select_source(&mut facts, next.epoch, None);
        assert!(!next_dispatch.current());
        assert!(active.live(next.epoch));
        SourceChange::request_once(&mut Some(next.clone()), &worker, next.epoch);
        assert!(facts.source.changing());
        assert!(facts.source.receive_change());
    }

    #[test]
    fn readiness_belongs_to_the_pending_preparation_until_shutdown() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let mut facts = worker.lifecycle.lock();
        facts.status.phase = SessionPhase::Starting;
        prepare_source(&worker.lifecycle, &mut facts).unwrap();
        let first = facts.source.preparation.as_ref().unwrap().epoch;
        let withdrawn = SourcePreparation {
            epoch: first, startup: None,
            pending: Arc::downgrade(facts.source.preparation.as_ref().unwrap()),
        };
        assert!(withdrawn.current());
        let report = |epoch| worker.source_ready(epoch, ForegroundApproval::fixture_ordinary(), None);
        report(first);
        facts.source.cancel_preparation(&worker.lifecycle);
        prepare_source(&worker.lifecycle, &mut facts).unwrap();
        assert!(!withdrawn.current());
        let next = facts.source.preparation.as_ref().unwrap().epoch;
        let mut take = || super::super::ControllerUpdates::drain(&mut receive).unwrap().source_ready.unwrap();
        take().apply(&worker.lifecycle, &mut facts);
        assert!(facts.source.ready.is_none());
        report(next);
        report(first);
        take().apply(&worker.lifecycle, &mut facts);
        let selected = facts.source.ready.take().unwrap();
        assert_eq!(selected.epoch, next);
        facts.source.cancel_preparation(&worker.lifecycle);
        assert!(!selected.pending(&facts));
        assert!(!source_preparation_current(&facts, next));
        prepare_source(&worker.lifecycle, &mut facts).unwrap();
        report(facts.source.preparation.as_ref().unwrap().epoch);
        worker.lifecycle.environment.session_end.get_or_init(|| super::super::environment::SessionEnd {
            started: std::time::Instant::now(), cutoff: Ok(QpcTick(5)),
        });
        take().apply(&worker.lifecycle, &mut facts);
        assert!(facts.source.ready.is_none());
    }

    #[test]
    fn selector_and_controller_share_the_blind_trace_limit() {
        use crate::package::metadata::SourceBlindReason;
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let interval = |start, end| SourceBlindInterval {
            epoch: AdmissionEpoch(1), start_t_us: SessionTimeUs(start), before_t_us: SessionTimeUs(end),
            reason: SourceBlindReason::FocusSuspended,
        };
        let mut facts = worker.lifecycle.lock();
        worker.record_source_blind(interval(1, 1));
        assert!(receive.try_recv().is_err());
        push_source_blind(&mut facts, interval(5, 6));
        worker.record_source_blind(interval(3, 4));
        worker.record_source_blind(interval(1, 2));
        merge_milestones(&mut facts.source.evidence, super::super::ControllerUpdates::drain(&mut receive).unwrap().milestones.unwrap());
        let snapshot = source_evidence(&facts).unwrap();
        assert_eq!(snapshot.blind.iter().map(|row| row.start_t_us.0).collect::<Vec<_>>(), [1, 3, 5]);
        facts.source.evidence.blind.resize(MAX_SOURCE_TRACE, interval(5, 6));
        worker.record_source_blind(interval(7, 8));
        merge_milestones(&mut facts.source.evidence, super::super::ControllerUpdates::drain(&mut receive).unwrap().milestones.unwrap());
        assert_eq!(facts.source.evidence.blind.len(), MAX_SOURCE_TRACE);
        assert!(facts.source.evidence.truncated);
    }

    #[test]
    fn source_stop_does_not_wait_for_facts_and_cleanup_keeps_the_first_cause() {
        use crate::protocol::{ClockOrigin, QpcFrequency};
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let mut facts = worker.lifecycle.lock();
        facts.bounds.origin.get_or_init(|| ClockOrigin {
            origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN),
        });
        worker.required_elevated_hook_failed(false);
        assert!(worker.stop_requested());
        assert!(worker.attempt_failed());
        let primary = worker.source_failure().unwrap();
        assert_eq!(primary.reason, SourceFailureReason::RequiredHook);
        assert!(facts.source.evidence.failure.is_none());
        worker.source_finalization_failed(screen_fix_elevated::Failure::Protocol);
        receive_source_failure(&worker.lifecycle, &mut facts);
        facts.receive_source_history(super::super::ControllerUpdates::drain(&mut receive).unwrap().milestones.unwrap());
        assert_eq!(facts.source.evidence.failure, Some(primary));
        assert_eq!(facts.source.evidence.cleanup_failure.unwrap().stage, SourceStage::Cleanup);
    }

    #[test]
    fn r17_ctx10_elevated_cut_scope() {
        use std::num::{NonZeroU32, NonZeroU64};
        use crate::protocol::{FocusGeneration, WindowId, ipc::{ProcessInstance, elevated::WindowInstance}};
        let visit = VisitBinding {
            epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN, witness_revision: 0,
            foreground: WindowInstance {
                window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 }, thread: NonZeroU32::MIN,
            },
            focus_generation: FocusGeneration(1), focus_revision: 1, resync_revision: NonZeroU64::MIN,
        };
        let clock = crate::protocol::ClockOrigin {
            origin_qpc: QpcTick(0),
            qpc_frequency: crate::protocol::QpcFrequency(NonZeroU64::new(10_000_000).unwrap()),
        };
        // Same geometry, epoch and timestamps. Only the cause is different.
        for only_focus in [false,true] {
            let mut coverage = VisitCoverage::default();
            coverage.delivered_input(visit,QpcTick(10),QpcTick(251));
            if only_focus { coverage.restrict_focus_input(visit,QpcTick(127)); }
            else { coverage.restrict_input(visit,QpcTick(127)); }
            let cuts = coverage.input_cuts(clock).ok().unwrap();
            assert_eq!(cuts.len(),1);
            let current = cuts[0];
            assert_eq!((current.start.0,current.end.0),(12,26));
            assert_eq!(current.keys_only, only_focus);
            for t in [11,12,25,26] {
                let inside = current.start.0<=t && t<current.end.0;
                let remove_pointer = inside && !current.keys_only;
                assert_eq!(remove_pointer,!only_focus && matches!(t,12|25));
                assert_eq!(inside,matches!(t,12|25));
            }
        }
        let mut coverage = VisitCoverage::default();
        coverage.delivered_input(visit, QpcTick(10), QpcTick(251));
        coverage.restrict_focus_input(visit, QpcTick(127));
        coverage.restrict_input(visit, QpcTick(200));
        let cuts = coverage.input_cuts(clock).ok().unwrap();
        assert_eq!(cuts.len(), 2);
        assert!(cuts.iter().any(|c| c.keys_only && c.start.0 == 12));
        assert!(cuts.iter().any(|c| !c.keys_only && c.start.0 == 20));
    }

    #[test]
    fn input_finishes_visits_before_tail_and_forwards_late_cuts() {
        use std::num::{NonZeroU32, NonZeroU64};
        use crate::protocol::{FocusGeneration, WindowId, ipc::{ProcessInstance, elevated::WindowInstance}};
        let visit = VisitBinding {
            epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN, witness_revision: 0,
            foreground: WindowInstance {
                window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 0 }, thread: NonZeroU32::MIN,
            },
            focus_generation: FocusGeneration(0), focus_revision: 0, resync_revision: NonZeroU64::MIN,
        };
        let two = NonZeroU64::new(2).unwrap();
        for second in [
            VisitBinding { grant: two, source_generation: two, ..visit },
            VisitBinding { focus_generation: FocusGeneration(1), focus_revision: 1, ..visit },
            VisitBinding { resync_revision: two, ..visit },
        ] {
            check_forwarded_cut(visit, second);
        }
    }

    fn check_forwarded_cut(visit: VisitBinding, second: VisitBinding) {
        use crate::session::AdmissionBoundary;
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let closed = AdmissionBoundary { epoch: visit.epoch, qpc: QpcTick(35), time: SessionTimeUs(35) };
        let mut facts = worker.lifecycle.lock();
        facts.bounds.opened = Some(AdmissionBoundary { qpc: QpcTick(0), time: SessionTimeUs(0), ..closed });
        let mut coverage = VisitCoverage::default();
        let clock = crate::protocol::ClockOrigin {
            origin_qpc: QpcTick(0),
            qpc_frequency: crate::protocol::QpcFrequency(std::num::NonZeroU64::new(10_000_000).unwrap()),
        };
        coverage.delivered_input(visit, QpcTick(10), QpcTick(250));
        coverage.delivered_input(second, QpcTick(260), QpcTick(350));
        coverage.restrict_input(second, QpcTick(350));
        coverage.record(visit, SessionTimeUs(1), SessionTimeUs(20));
        coverage.restrict_input(visit, QpcTick(120));
        coverage.restrict(&worker, visit, SessionTimeUs(12));
        coverage.record(visit, SessionTimeUs(1), SessionTimeUs(25));
        coverage.record(second, SessionTimeUs(26), SessionTimeUs(40));
        assert_eq!(coverage.finish(&worker, Some(closed)), Some(closed.time));
        assert!(coverage.finish(&worker, None).is_none());
        coverage.restrict_input(visit, QpcTick(100));
        coverage.restrict(&worker, visit, SessionTimeUs(10));
        let batch = super::super::ControllerUpdates::drain(&mut receive).unwrap();
        for row in batch.visits { row.apply(&mut facts); }
        assert_eq!(facts.source.intervals[0].evidence.before_t_us, SessionTimeUs(12));
        for cut in batch.visit_cuts { cut.apply(&mut facts); }
        assert_eq!(facts.source.intervals[0].evidence.before_t_us, SessionTimeUs(10));
        assert_eq!(facts.source.intervals[1].evidence.before_t_us, closed.time);
        assert!(receive.try_recv().is_err());
        // A later receipt cannot widen the old interval. The opening itself
        // is excluded once its before boundary reaches the start.
        coverage.restrict_input(visit, QpcTick(140));
        coverage.restrict(&worker, visit, SessionTimeUs(14));
        let batch = super::super::ControllerUpdates::drain(&mut receive).unwrap();
        for cut in batch.visit_cuts { cut.apply(&mut facts); }
        let evidence = source_evidence(&facts).unwrap();
        assert_eq!(evidence.intervals.len(), 2);
        assert_eq!(evidence.intervals[0].before_t_us, SessionTimeUs(10));
        coverage.restrict_input(visit, QpcTick(10));
        coverage.restrict(&worker, visit, SessionTimeUs(1));
        let batch = super::super::ControllerUpdates::drain(&mut receive).unwrap();
        for cut in batch.visit_cuts { cut.apply(&mut facts); }
        let evidence = source_evidence(&facts).unwrap();
        assert_eq!(evidence.intervals.len(), 1);
        assert_eq!(evidence.intervals[0].start_t_us, SessionTimeUs(26));
        assert_eq!(evidence.intervals[0].before_t_us, closed.time);
        let cuts = coverage.take_input_cuts(clock).unwrap();
        assert_eq!(cuts.len(), 1);
        assert_eq!((cuts[0].start, cuts[0].end), (SessionTimeUs(1), SessionTimeUs(25)));

        // A whole non-empty cut may fit inside one stored microsecond.
        coverage.delivered_input(visit, QpcTick(1200), QpcTick(1209));
        coverage.restrict_input(visit, QpcTick(1201));
        let cuts = coverage.take_input_cuts(clock).unwrap();
        assert_eq!(cuts.len(), 1);
        assert_eq!((cuts[0].start, cuts[0].end), (SessionTimeUs(120), SessionTimeUs(121)));
    }

    #[test]
    fn delayed_tail_restricts_only_its_opening_even_when_trace_is_full() {
        use crate::session::AdmissionBoundary;
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let epoch = AdmissionEpoch(1);
        let first = AdmissionBoundary { epoch, qpc: QpcTick(0), time: SessionTimeUs(0) };
        worker.lifecycle.lock().bounds.opened = Some(first);
        worker.lifecycle.lock().record_source_coverage(epoch, None, first.time, SessionTimeUs(20));
        let tail = UncertifiedInputTail { first_t_us: SessionTimeUs(15), cutoff_t_us: SessionTimeUs(20), reason: None };
        worker.record_uncertified_tail(epoch, tail);
        let next = AdmissionEpoch(2);
        worker.lifecycle.lock().bounds.opened = Some(AdmissionBoundary {
            epoch: next, qpc: QpcTick(25), time: SessionTimeUs(25),
        });
        worker.lifecycle.lock().record_source_coverage(next, None, SessionTimeUs(25), SessionTimeUs(35));
        let mut facts = worker.lifecycle.lock();
        facts.source.evidence.uncertified_tails.resize(MAX_SOURCE_TRACE, SourceTail { epoch, tail });
        facts.receive_source_history(super::super::ControllerUpdates::drain(&mut receive).unwrap().milestones.unwrap());
        assert_eq!(facts.source.intervals[0].evidence.before_t_us, tail.first_t_us);
        assert_eq!(facts.source.intervals[1].evidence.before_t_us, SessionTimeUs(35));
        assert!(facts.source.evidence.truncated);
    }

    #[test]
    fn late_closure_caps_source_coverage_in_both_arrival_orders() {
        use crate::session::AdmissionBoundary;
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = super::super::super::pipeline::channel::channel(Default::default());
        worker.updates = Some(send);
        let mut drain = || super::super::ControllerUpdates::drain(&mut receive).unwrap().ordinary.unwrap().apply(&mut worker.lifecycle.lock());
        let epoch = AdmissionEpoch(1);
        let opened = AdmissionBoundary { epoch, qpc: QpcTick(0), time: SessionTimeUs(0) };
        let closed = AdmissionBoundary { qpc: QpcTick(20), time: SessionTimeUs(20), ..opened };
        worker.lifecycle.lock().bounds.opened = Some(opened);
        worker.ordinary_coverage(epoch, SessionTimeUs(0), SessionTimeUs(30));
        drain();
        worker.lifecycle.lock().close_source_interval(closed);
        worker.ordinary_coverage(epoch, SessionTimeUs(15), SessionTimeUs(40));
        drain();
        let next = AdmissionEpoch(2);
        {
            let mut facts = worker.lifecycle.lock();
            facts.bounds.closed = None;
            facts.bounds.opened = Some(AdmissionBoundary { epoch: next, ..closed });
        }
        worker.ordinary_coverage(next, SessionTimeUs(25), SessionTimeUs(35));
        worker.ordinary_coverage(epoch, SessionTimeUs(22), SessionTimeUs(38));
        worker.ordinary_coverage(next, SessionTimeUs(26), SessionTimeUs(31));
        drain();
        let evidence = source_evidence(&worker.lifecycle.lock()).unwrap();
        let ends: Vec<_> = evidence.intervals.iter().map(|row| (row.epoch, row.before_t_us)).collect();
        assert_eq!(ends, [(epoch, SessionTimeUs(20)), (next, SessionTimeUs(35))]);
    }

    #[test]
    fn elevated_read_expires_on_pause_and_stays_expired_after_resume() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let mut facts = worker.lifecycle.lock();
        let epoch = AdmissionEpoch(1);
        facts.source.elevated_epoch = Some(epoch);
        let change = facts.source.open_change_input(epoch);
        let proof = worker.elevated_proof(&change);
        assert!(proof.current());
        facts.source.close_elevated(epoch);
        assert!(!proof.current());
        let next = AdmissionEpoch(2);
        facts.source.elevated_epoch = Some(next);
        let resumed = worker.elevated_proof(&facts.source.open_change_input(next));
        assert!(resumed.current());
        assert!(!proof.current());
        worker.request_stop();
        assert!(!resumed.current());
    }

    #[test]
    fn media_lose_authorization_on_the_change_request() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let epoch = AdmissionEpoch(1);
        let change = {
            let mut facts = worker.lifecycle.lock();
            facts.status.phase = SessionPhase::Recording;
            facts.bounds.opened = Some(crate::session::AdmissionBoundary {
                epoch, qpc: QpcTick(1), time: SessionTimeUs(1),
            });
            facts.source.elevated_epoch = Some(epoch);
            facts.source.open_change_input(epoch)
        };
        let proof = worker.elevated_proof(&change);
        assert!(proof.current());
        SourceChange::request_once(&mut Some(change), &worker, epoch);
        assert!(!proof.current());
        assert!(worker.lifecycle.lock().source.receive_change());
        assert!(!proof.current());
    }

    #[test]
    fn ordinary_publication_rechecks_input_channel_while_controller_is_busy() {
        use crate::platform::windows::pipeline::{Boundaries, Pipeline, InputOpening};
        use crate::session::AdmissionBoundary;
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let pipeline = Arc::new(Pipeline::new([crate::protocol::MonitorId(1)].into_iter()));
        let notify = pipeline.notifier();
        let mut input = notify.connect_buffer_boundaries().unwrap();
        let epoch = AdmissionEpoch(1);
        let boundary = AdmissionBoundary { epoch, time: SessionTimeUs(0), qpc: QpcTick(0) };
        let _busy = worker.lifecycle.lock();
        notify.publish_boundaries(Boundaries {
            input_opening: Some(InputOpening { boundary, elevated: false, tick_anchor: None }),
            ..Default::default()
        });
        assert!(input.source_active(epoch, false));
        assert!(!input.source_active(epoch, true));
        assert!(!input.source_active(AdmissionEpoch(2), false));
        notify.publish_boundaries(Boundaries {
            cutoff: Some((boundary, InputOpening { boundary, elevated: false, tick_anchor: None })),
            ..Default::default()
        });
        assert!(!input.source_active(epoch, false));
    }
}
