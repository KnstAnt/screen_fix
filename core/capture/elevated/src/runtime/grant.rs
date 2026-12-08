use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex, PoisonError, atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::{Acquire, AcqRel, Release}}},
    time::Instant,
};

use screen_fix_protocol::{
    QpcTick, RequestId,
    ipc::{FocusAtReceipt, ProducerGap, elevated::{
        VisitBinding,
        runtime::{Activation, ApprovalKey, CoverageReason, GrantRequest, IdentityClaim, Lease, Revocation},
    }},
};

use crate::{deadline::Cancellation, process::Process, win::{Failure, Handle, Result}};
use super::{
    AtomicState, State,
    lifetime::{Lifetime, qpc},
    timing::{ESSENTIAL_PROGRESS, LEASE, POLL},
    witness::{Foreground, Snapshot, Target, View},
};

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Preparing,
    Armed,
    Opening,
    Active,
    Suspended,
    Closed,
}

impl Phase {
    /// The phases from activation on, which bind the lease to the visit epoch.
    fn activated(self) -> bool { !matches!(self, Self::Preparing | Self::Armed) }
}

impl State for Phase {
    const ALL: &'static [Self] = &[Self::Preparing, Self::Armed, Self::Opening, Self::Active, Self::Suspended, Self::Closed];

    fn raw(self) -> u8 { self as u8 }
}

struct Focus {
    binding: VisitBinding,
    native: Option<FocusAtReceipt>,
    abort: Arc<Cancellation>,
    progress: Coverage,
    delivered_held: Option<(RequestId, QpcTick)>,
}

impl Focus {
    fn new(binding: VisitBinding, native: Option<FocusAtReceipt>) -> Result<Self> {
        Ok(Self {
            binding, native, abort: Arc::new(Cancellation::new()?), progress: Coverage::default(), delivered_held: None,
        })
    }

    /// The focus is bound to `visit` and its evidence is not aborted.
    fn live(&self, visit: VisitBinding) -> bool {
        self.binding == visit && self.abort.check().is_ok()
    }
}

#[derive(Default)]
struct Coverage {
    input: [i64; screen_fix_protocol::ipc::Producer::ALL.len()],
    context: i64,
    uncertain: Option<Cut>,
    input_loss: Option<InputLoss>,
}

/// A revocation reason and the cut before which evidence can stay certified.
#[derive(Clone, Copy)]
pub(super) struct Cut {
    pub(super) reason: Revocation,
    pub(super) before: QpcTick,
}

#[derive(Clone, Copy)]
pub(super) struct InputLoss {
    pub(super) before: QpcTick,
    pub(super) reason: CoverageReason,
    pub(super) gap: Option<ProducerGap>,
}

/// An input binding reopened after an input loss.
pub(super) struct Reopened {
    pub(super) previous: VisitBinding,
    pub(super) visit: VisitBinding,
    pub(super) loss: InputLoss,
    pub(super) resync_after_qpc: QpcTick,
}

/// The per-connection state that every grant of the connection shares.
pub(super) struct Session {
    /// The Recorder process.
    pub(super) peer: Arc<Process>,
    pub(super) witness: View,
    pub(super) lifetime: Arc<Lifetime>,
    /// The connection's cancellation.
    pub(super) stop: Arc<Cancellation>,
    pub(super) approved: Box<[ApprovalKey]>,
}

pub(super) struct Grant {
    session: Arc<Session>,
    target: Target,
    armed_qpc: QpcTick,
    stop: Cancellation,
    focus: Mutex<Focus>,
    phase: AtomicState<Phase>,
    lower_qpc: AtomicI64,
    expires_qpc: AtomicI64,
    hook_revision: AtomicU64,
    scope_serial: AtomicU64,
    input_paused: AtomicBool,
    /// Latched when a token verification of the pinned target fails. Token
    /// facts are queried on prepare, renewal and egress batch boundaries;
    /// per-record checks read this result (E3).
    token_failed: AtomicBool,
}

impl Grant {
    pub(super) fn prepare(request: GrantRequest, lease: Lease, session: Arc<Session>) -> Result<Arc<Self>> {
        let now = qpc()?;
        if request.lease != lease.sequence || lease.epoch.is_some()
            || request.expires_qpc <= now
            || request.expires_qpc > session.lifetime.after(now, LEASE)?
            || request.visit.foreground != request.foreground.target
            || request.visit.epoch.0 == 0 || request.visit.focus_generation.0 == 0
            || request.visit.resync_revision != NonZeroU64::MIN
            || !session.approved.contains(&request.foreground.approval)
        {
            return Err(Failure::Protocol);
        }
        let observed = session.witness.read()?.ok_or(Failure::Witness)?;
        let target = Target::prove(observed.foreground.ok_or(Failure::TargetChanged)?, &request.foreground, &session.peer)?;
        // D-9 A: the collector's independent proof of the approval key. It
        // canonicalizes the live process's own image, never a supplied path.
        let image = String::from_utf16(&target.process.win32_image()?).map_err(|_| Failure::TargetAccess)?;
        let canonical = screen_fix_native_observation::identity::canonical_image(&image).ok_or(Failure::TargetAccess)?;
        if canonical != request.foreground.approval.as_str() {
            return Err(Failure::TargetAccess);
        }
        let expires_qpc = AtomicI64::new(request.expires_qpc.0);
        let hook_revision = AtomicU64::new(request.visit.focus_revision);
        let focus = Focus::new(request.visit, None)?;
        let grant = Arc::new(Self {
            target, expires_qpc, hook_revision, focus: Mutex::new(focus), armed_qpc: qpc()?, session,
            stop: Cancellation::new()?, phase: AtomicState::new(Phase::Preparing), lower_qpc: AtomicI64::new(0),
            scope_serial: AtomicU64::new(1), input_paused: AtomicBool::new(false), token_failed: AtomicBool::new(false),
        });
        grant.check(true)?;
        Ok(grant)
    }

    pub(super) fn session(&self) -> &Session { &self.session }

    pub(super) fn target(&self) -> &Target { &self.target }

    /// The QPC sampled when the grant was prepared. No evidence of the grant
    /// is certified before it.
    pub(super) fn armed_qpc(&self) -> QpcTick { self.armed_qpc }

    /// The event signalled when the grant is revoked.
    pub(super) fn stop_event(&self) -> &Handle { self.stop.handle() }

    pub(super) fn visit(&self) -> VisitBinding {
        // The binding is replaced whole, so a poisoned lock still holds a
        // complete one; the scope checks fail closed on poison.
        self.focus.lock().unwrap_or_else(PoisonError::into_inner).binding
    }

    pub(super) fn expected_focus(&self, visit: VisitBinding) -> Option<FocusAtReceipt> {
        let focus = self.focus.lock().ok()?;
        (focus.binding == visit).then_some(focus.native).flatten()
    }

    pub(super) fn qualify_egress(&self, visit: VisitBinding, held: bool) -> Option<Arc<Cancellation>> {
        let cancel = self.evidence_cancel(visit)?;
        let checked = self.read_open(held);
        if matches!(checked, Err(Failure::TargetChanged | Failure::TokenIdentity(_) | Failure::ProcessIdentity))
            && !self.session.witness.dirty()
            && let Ok(now) = qpc()
            && self.loss(now).is_none()
        {
            self.mark_uncertain(visit, self.armed_qpc);
        }
        (checked.is_ok() && self.witnessed_at(visit).is_some()).then_some(cancel)
    }

    pub(super) fn evidence_cancel(&self, visit: VisitBinding) -> Option<Arc<Cancellation>> {
        let focus = self.focus.lock().ok()?;
        focus.live(visit).then(|| Arc::clone(&focus.abort))
    }

    pub(super) fn native_focus(&self) -> Option<FocusAtReceipt> {
        let current = self.target.window;
        let proof = screen_fix_native_observation::identity::WindowProcess {
            window: current.window, process: self.target.process.instance(), thread: current.thread,
        };
        screen_fix_native_observation::windows::FocusSnapshot::read(proof).map(|snapshot| snapshot.focus)
    }

    pub(super) fn loss(&self, now: QpcTick) -> Option<Cut> {
        let (binding, uncertain) = match self.focus.lock() {
            Ok(focus) => (focus.binding, focus.progress.uncertain),
            Err(_) => return Some(Cut { reason: Revocation::WitnessLost, before: self.armed_qpc }),
        };
        if uncertain.is_some() { return uncertain; }
        let expiry = QpcTick(self.expires_qpc.load(Acquire));
        if now >= expiry {
            return Some(Cut { reason: Revocation::Expired, before: expiry });
        }
        let witness = &self.session.witness;
        let view = match witness.read() {
            Ok(Some(view)) if self.session.lifetime.witness_healthy(now) => view,
            _ => return Some(Cut { reason: Revocation::WitnessLost, before: self.armed_qpc }),
        };
        let cut = |reason| Some(Cut {
            reason,
            before: witness.boundary_since(binding.focus_revision).unwrap_or(QpcTick(0)).min(now).max(self.armed_qpc),
        });
        if !view.safe {
            return cut(Revocation::Environment);
        }
        if view.foreground != Some(self.target.window) || view.revision != binding.witness_revision {
            return cut(Revocation::Foreground);
        }
        if view.focus_revision != binding.focus_revision {
            return cut(Revocation::Focus);
        }
        None
    }

    /// The scope check. A detailed check also proves the target binding and
    /// native focus, then repeats the scope check.
    pub(super) fn check(&self, detailed: bool) -> Result<QpcTick> {
        let now = self.check_scope()?;
        if !detailed { return Ok(now); }
        self.check_target()?;
        self.check_scope()
    }

    fn check_scope(&self) -> Result<QpcTick> {
        let now = qpc()?;
        self.session.stop.check()?;
        self.stop.check()?;
        self.session.lifetime.check(now)?;
        if self.session.witness.dirty() { return Err(Failure::ScopeClosed); }
        if self.loss(now).is_some() || Foreground::read() != Some(self.target.window) {
            return Err(Failure::TargetChanged);
        }
        Ok(now)
    }

    fn check_target(&self) -> Result<()> {
        if self.token_failed.load(Acquire) { return Err(Failure::TargetChanged); }
        self.target.bound()?;
        let expected = self.focus.lock().map_err(|_| Failure::Supervisor)?.native;
        if expected.is_some_and(|focus| self.native_focus() != Some(focus)) {
            return Err(Failure::TargetChanged);
        }
        Ok(())
    }

    /// Query the pinned target's token facts and liveness (E3).
    pub(super) fn verify_token(&self) -> Result<()> {
        let verified = crate::process::verify_capture_target(&self.session.peer, &self.target.process);
        if verified.is_err() { self.token_failed.store(true, Release); }
        verified
    }

    /// Proves a window other than the target against the approved
    /// executables.
    pub(super) fn prove_other(&self, local: Foreground, claim: &IdentityClaim) -> Result<Target> {
        self.check(false)?;
        if !self.session.approved.contains(&claim.approval) {
            return Err(Failure::TargetAccess);
        }
        let target = Target::prove(local, claim, &self.session.peer)?;
        self.check(false)?;
        Ok(target)
    }

    pub(super) fn observe_readiness_focus(&self) -> Result<FocusAtReceipt> {
        self.check(true)?;
        let native = self.native_focus().ok_or(Failure::TargetChanged)?;
        self.focus.lock().map_err(|_| Failure::Supervisor)?.native = Some(native);
        self.check(true)?;
        Ok(native)
    }

    pub(super) fn arm(&self) -> Result<()> {
        self.check(true)?;
        self.transition(Phase::Preparing, Phase::Armed)
    }

    pub(super) fn suspend_focus(&self) -> Result<bool> {
        let focus = self.focus.lock().map_err(|_| Failure::Supervisor)?;
        if self.phase.load() == Phase::Suspended { return Ok(false); }
        self.transition(Phase::Active, Phase::Suspended)?;
        focus.abort.cancel();
        Ok(true)
    }

    pub(super) fn refresh_focus(
        &self, previous: VisitBinding, next: VisitBinding, lease: Lease,
    ) -> Result<(FocusAtReceipt, QpcTick)> {
        if self.phase.load() != Phase::Suspended || previous != self.visit()
            || next != (VisitBinding { focus_generation: next.focus_generation, focus_revision: next.focus_revision, ..previous })
            || next.focus_generation.0 <= previous.focus_generation.0 || next.focus_revision <= previous.focus_revision
            || lease.epoch != Some(next.epoch)
        {
            return Err(Failure::Protocol);
        }
        let session = &self.session;
        session.stop.check()?;
        self.stop.check()?;
        session.lifetime.check(qpc()?)?;
        self.verify_token()?;
        self.target.bound()?;
        let view = session.witness.read()?.filter(|view| view.binds(next, self.target.window))
            .ok_or(Failure::TargetChanged)?;
        let native = self.native_focus().ok_or(Failure::TargetChanged)?;
        let now = qpc()?;
        if now >= QpcTick(self.expires_qpc.load(Acquire)) || view.observed > now {
            return Err(Failure::TargetChanged);
        }
        let mut focus = self.focus.lock().map_err(|_| Failure::Supervisor)?;
        let opened = Focus::new(next, Some(native))?;
        if focus.binding != previous || session.witness.dirty() || session.witness.revision() != next.focus_revision {
            return Err(Failure::TargetChanged);
        }
        self.transition(Phase::Suspended, Phase::Opening)?;
        self.lower_qpc.store(now.0, Release);
        *focus = opened;
        self.hook_revision.store(next.focus_revision, Release);
        self.input_paused.store(false, Release);
        self.bump_scope()?;
        Ok((native, now))
    }

    pub(super) fn activate(&self, command: Activation, lease: Lease) -> Result<QpcTick> {
        self.verify_token()?;
        let now = self.check(true)?;
        if command.visit != self.visit() || lease.epoch != Some(command.visit.epoch)
            || command.lease != lease.sequence || command.opening_qpc < self.armed_qpc || command.opening_qpc > now
        {
            return Err(Failure::Protocol);
        }
        self.lower_qpc.store(now.0, Release);
        self.transition(Phase::Armed, Phase::Opening)?;
        Ok(now)
    }

    /// The lower bound of readable evidence while reads are open. A held
    /// read is also open during the opening phase.
    pub(super) fn read_floor(&self, held: bool) -> Result<QpcTick> {
        self.read_scope(held)?;
        Ok(QpcTick(self.lower_qpc.load(Acquire)))
    }

    /// Reads are open and the detailed check passes; returns its time.
    pub(super) fn read_open(&self, held: bool) -> Result<QpcTick> {
        self.read_scope(held)?;
        self.check_target()?;
        self.check_scope()
    }

    fn read_scope(&self, held: bool) -> Result<QpcTick> {
        let phase = self.phase.load();
        if phase != Phase::Active && !(held && phase == Phase::Opening) {
            return Err(Failure::TargetChanged);
        }
        let now = self.check_scope()?;
        if self.input_paused.load(Acquire) { return Err(Failure::ScopeClosed); }
        Ok(now)
    }

    pub(super) fn opening(&self) -> bool { self.phase.load() == Phase::Opening }

    pub(super) fn deliver_held(&self, visit: VisitBinding, request: RequestId, sample: QpcTick) {
        if let Ok(mut focus) = self.focus.lock() && focus.binding == visit
            && self.opening() && focus.abort.check().is_ok()
        {
            focus.delivered_held = Some((request, sample));
        }
    }

    pub(super) fn held_delivered(&self, visit: VisitBinding, request: RequestId, sample: QpcTick) -> bool {
        self.focus.lock().is_ok_and(|focus| focus.live(visit) && focus.delivered_held == Some((request, sample)))
    }

    pub(super) fn finish_opening(&self, sample: QpcTick) -> Result<()> {
        let floor = self.read_floor(true)?;
        if sample < floor || sample > self.check(true)? || self.phase.load() != Phase::Opening {
            return Err(Failure::TargetChanged);
        }
        self.lower_qpc.store(sample.0, Release);
        self.transition(Phase::Opening, Phase::Active)
    }

    pub(super) fn renew(&self, lease: Lease) -> Result<()> {
        if lease.epoch.is_some_and(|epoch| epoch != self.visit().epoch)
            || self.phase.load().activated() && lease.epoch != Some(self.visit().epoch)
        {
            return Err(Failure::TargetChanged);
        }
        let now = qpc()?;
        if self.phase.load() == Phase::Suspended {
            if self.loss(now).is_some_and(|cut| cut.reason != Revocation::Focus) {
                return Err(Failure::TargetChanged);
            }
            self.target.bound()?;
        } else {
            self.check(true)?;
        }
        self.verify_token()?;
        let bound = self.session.lifetime.after(lease.controller_qpc.min(lease.pump_qpc), LEASE)?;
        if bound <= now { return Err(Failure::LeaseExpired); }
        self.expires_qpc.store(bound.0, Release);
        Ok(())
    }

    pub(super) fn hook_open(&self) -> bool {
        let session = &self.session;
        self.phase.load() == Phase::Active && !self.input_paused.load(Acquire)
            && !session.witness.dirty() && session.witness.revision() == self.hook_revision.load(Acquire)
            && self.stop.check().is_ok() && session.stop.check().is_ok()
            && qpc().is_ok_and(|now| now.0 < self.expires_qpc.load(Acquire)
                && session.lifetime.lease_current(now) && session.lifetime.witness_healthy(now))
    }

    pub(super) fn hook_stamp(&self) -> Option<u64> {
        let serial = self.scope_serial();
        (self.hook_open() && self.scope_serial() == serial).then_some(serial)
    }

    pub(super) fn scope_serial(&self) -> u64 { self.scope_serial.load(Acquire) }

    fn bump_scope(&self) -> Result<()> {
        self.scope_serial.try_update(AcqRel, Acquire, |serial| serial.checked_add(1))
            .map(|_| ()).map_err(|_| Failure::Supervisor)
    }

    pub(super) fn input_loss(&self, visit: VisitBinding, loss: InputLoss) {
        if let Ok(mut focus) = self.focus.lock() && focus.binding == visit
            && self.phase.load() == Phase::Active && focus.abort.check().is_ok()
        {
            focus.progress.input_loss = Some(loss);
            self.input_paused.store(true, Release);
            focus.abort.cancel();
        }
    }

    pub(super) fn reopen_input(&self) -> Result<Option<Reopened>> {
        if !self.input_paused.load(Acquire) { return Ok(None); }
        let now = self.check(true)?;
        let mut focus = self.focus.lock().map_err(|_| Failure::Supervisor)?;
        let Some(loss) = focus.progress.input_loss else { return Ok(None); };
        let previous = focus.binding;
        let revision = previous.resync_revision.get().checked_add(1).and_then(NonZeroU64::new).ok_or(Failure::Supervisor)?;
        let next = VisitBinding { resync_revision: revision, ..previous };
        let opened = Focus::new(next, focus.native)?;
        self.transition(Phase::Active, Phase::Opening)?;
        self.lower_qpc.store(now.0, Release);
        *focus = opened;
        self.bump_scope()?;
        self.input_paused.store(false, Release);
        Ok(Some(Reopened { previous, visit: next, loss, resync_after_qpc: now }))
    }

    pub(super) fn essential_stalled(&self, now: QpcTick) -> Result<bool> {
        if self.phase.load() != Phase::Active || self.input_paused.load(Acquire) {
            return Ok(false);
        }
        let floor = self.lower_qpc.load(Acquire);
        let focus = self.focus.lock().map_err(|_| Failure::Supervisor)?;
        let least = focus.progress.input.into_iter().min().unwrap_or(0)
            .min(focus.progress.context).max(floor);
        Ok(now.0.saturating_sub(least) >= self.session.lifetime.ticks(ESSENTIAL_PROGRESS)?)
    }

    pub(super) fn input_progress(&self, visit: VisitBinding, progress: screen_fix_protocol::ipc::ProducerProgress) {
        let index = progress.producer.index();
        self.credit(visit, progress.before_qpc, |coverage| &mut coverage.input[index]);
    }

    pub(super) fn context_progress(&self, visit: VisitBinding, before_qpc: QpcTick) {
        self.credit(visit, before_qpc, |coverage| &mut coverage.context);
    }

    fn credit(&self, visit: VisitBinding, before: QpcTick, slot: impl FnOnce(&mut Coverage) -> &mut i64) {
        // A completed write can belong to a closed visit. Qualification is a
        // separate operation, after a fresh witness and exact binding check.
        let Ok(now) = self.check(true) else { return };
        let session = &self.session;
        let Ok(Some(witness)) = session.witness.read() else { return };
        if let Ok(mut focus) = self.focus.lock()
            && focus.live(visit)
            && self.phase.load() == Phase::Active && !session.witness.dirty() && session.witness.revision() == visit.focus_revision
            && witness.revision == visit.witness_revision
            && witness.focus_revision == visit.focus_revision
            && session.lifetime.check(now).is_ok()
        {
            let previous = slot(&mut focus.progress);
            *previous = (*previous).max(before.min(now).min(witness.observed).0);
        }
    }

    pub(super) fn certified(&self, visit: VisitBinding, known_cut: QpcTick) -> QpcTick {
        let Ok(focus) = self.focus.lock() else { return self.armed_qpc.min(known_cut) };
        if focus.binding != visit {
            return self.armed_qpc.min(known_cut);
        }
        let input = focus.progress.input.into_iter().min().unwrap_or(0);
        let proven = QpcTick(input.min(focus.progress.context)).max(self.armed_qpc);
        known_cut.min(proven).min(focus.progress.uncertain.map_or(proven, |cut| cut.before))
            .min(focus.progress.input_loss.map_or(proven, |loss| loss.before))
    }

    pub(super) fn mark_uncertain(&self, visit: VisitBinding, before: QpcTick) {
        self.invalidate(visit, Revocation::WitnessLost, before);
    }

    pub(super) fn invalidate(&self, visit: VisitBinding, reason: Revocation, before: QpcTick) {
        if let Ok(mut focus) = self.focus.lock() && focus.binding == visit {
            if focus.progress.uncertain.is_none_or(|old| before < old.before) {
                focus.progress.uncertain = Some(Cut { reason, before });
            }
            focus.abort.cancel();
        }
    }

    pub(super) fn witnessed_at(&self, visit: VisitBinding) -> Option<QpcTick> {
        let witness = &self.session.witness;
        if witness.dirty() || self.visit() != visit { return None; }
        let snapshot = witness.read().ok().flatten()?;
        snapshot.binds(visit, self.target.window).then_some(snapshot.observed)
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.check().is_err() || self.session.stop.check().is_err()
    }

    pub(super) fn revoke(&self) {
        // Closing does not depend on the health of the lock.
        let focus = self.focus.lock().unwrap_or_else(PoisonError::into_inner);
        self.phase.store(Phase::Closed);
        focus.abort.cancel();
        drop(focus);
        self.stop.cancel();
    }

    /// Revokes a grant whose startup failed and joins its already started
    /// workers under the cleanup deadline. The workers are joined even when
    /// that deadline cannot be set; the error is returned after the join.
    pub(super) fn abandon(&self, join: impl FnOnce()) -> Result<()> {
        self.revoke();
        let cleanup = qpc().and_then(|now| self.session.lifetime.enter_cleanup(now));
        join();
        if cleanup.is_ok() {
            self.session.lifetime.end_cleanup();
        }
        cleanup
    }

    fn transition(&self, from: Phase, to: Phase) -> Result<()> {
        if self.phase.transition(from, to) { Ok(()) } else { Err(Failure::TargetChanged) }
    }
}

pub(super) fn await_witness(view: &View, cancellation: &Cancellation, until: Instant) -> Result<Snapshot> {
    while Instant::now() < until {
        cancellation.check()?;
        if let Some(view) = view.read()? {
            return Ok(view);
        }
        std::thread::park_timeout(POLL);
    }
    Err(Failure::Witness)
}
