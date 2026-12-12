use std::{
    num::NonZeroU64,
    sync::{Arc, atomic::{AtomicU8, AtomicBool, AtomicI64, AtomicU64, Ordering::{Acquire, AcqRel, Release}}},
};

use screen_fix_native_observation::fifo;
use screen_fix_protocol::{
    QpcTick,
    ipc::{FocusAtReceipt, ProducerGap, elevated::{
        VisitBinding,
        runtime::{Activation, ApprovalKey, CoverageReason, GrantRequest, IdentityClaim, Lease, Revocation},
    }},
};

use crate::{deadline::Cancellation, process::Process, win::{Failure, Handle, Result}};
use super::{
    AtomicState, State,
    lifetime::{Lifetime, qpc},
    timing::{ESSENTIAL_PROGRESS, LEASE},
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

enum LossReport {
    Input(InputLoss),
    Late(Cut),
    Uncertain(Cut),
}

struct ReportSender {
    channel: fifo::Sender<LossReport>,
    submitted: AtomicU8,
}

impl ReportSender {
    fn channel(wake: &Arc<fifo::Wake>) -> (Arc<Self>, fifo::Receiver<LossReport>) {
        let (channel, receiver) = fifo::channel_with_capacity(wake.clone(), 3);
        (Arc::new(Self { channel, submitted: AtomicU8::new(0) }), receiver)
    }

    const INPUT: u8 = 1;
    const LATE: u8 = 2;
    const UNCERTAIN: u8 = 4;
    const RETIRED: u8 = 8;

    fn send(&self, report: LossReport) -> bool {
        // Only the notices thread can report Late and it cancels this
        // binding before reading its next notice. All Uncertain reports
        // name the same armed QPC. Input keeps the first gap for resync.
        let bit = match &report {
            LossReport::Input(_) => Self::INPUT,
            LossReport::Late(_) => Self::LATE,
            LossReport::Uncertain(_) => Self::UNCERTAIN,
        };
        let old = self.submitted.fetch_or(bit, AcqRel);
        if old & (bit | Self::RETIRED) != 0 { return false; }
        self.channel.send(report);
        true
    }

    fn retire(&self) -> Result<()> {
        // A terminal report and retirement of its binding compete at this
        // single admission point, including a report still being enqueued.
        self.submitted.try_update(AcqRel, Acquire, |bits| {
            (bits & (Self::LATE | Self::UNCERTAIN | Self::RETIRED) == 0).then_some(bits | Self::RETIRED)
        }).map(|_| ()).map_err(|_| Failure::TargetChanged)
    }

}

#[derive(Clone)]
pub(super) struct BoundFocus {
    pub(super) visit: VisitBinding,
    pub(super) native: Option<FocusAtReceipt>,
    pub(super) abort: Arc<Cancellation>,
    serial: u64,
    reports: Arc<ReportSender>,
}

impl BoundFocus {
    fn new(visit: VisitBinding, native: Option<FocusAtReceipt>, serial: u64, reports: Arc<ReportSender>) -> Result<Self> {
        Ok(Self { visit, native, serial, reports, abort: Arc::new(Cancellation::new()?) })
    }
}

const CONTEXT: usize = screen_fix_protocol::ipc::Producer::ALL.len();
const STREAMS: usize = CONTEXT + 1;
type Watermark = (VisitBinding, QpcTick);
pub(super) type PublishedProgress = [Option<Watermark>; STREAMS];
pub(super) struct ProgressSenders {
    streams: [fifo::Sender<Watermark>; STREAMS],
    initial_reports: Arc<ReportSender>,
}

pub(super) struct DeliveredProgress {
    wake: Arc<fifo::Wake>,
    reports: fifo::Receiver<LossReport>,
    input_loss: Option<InputLoss>,
    earliest: Option<Cut>,
    inputs: [fifo::Receiver<Watermark>; STREAMS],
    binding: VisitBinding,
    through: [i64; STREAMS],
}

impl DeliveredProgress {
    pub(super) fn channel(wake: &Arc<fifo::Wake>, binding: VisitBinding) -> (ProgressSenders, Self) {
        let lanes: [_; STREAMS] = std::array::from_fn(|_| fifo::channel_with_capacity(wake.clone(), 1));
        let senders = std::array::from_fn(|i| lanes[i].0.clone());
        let (initial_reports, reports) = ReportSender::channel(wake);
        let outputs = ProgressSenders { streams: senders, initial_reports };
        let progress = Self {
            inputs: lanes.map(|(_, input)| input), binding, through: [0; STREAMS],
            wake: wake.clone(), reports, earliest: None, input_loss: None,
        };
        (outputs, progress)
    }

    fn receive_losses(&mut self) {
        while let Ok(report) = self.reports.try_recv() {
            match report {
                LossReport::Input(loss) => self.input_loss = Some(loss),
                LossReport::Late(cut) | LossReport::Uncertain(cut) => {
                    if self.earliest.is_none_or(|old| cut.before < old.before) {
                        self.earliest = Some(cut);
                    }
                }
            }
        }
    }

    fn cut(&mut self) -> Option<Cut> {
        self.receive_losses();
        self.earliest
    }

    pub(super) fn binding(&self) -> VisitBinding { self.binding }

    fn rebind(&mut self, binding: VisitBinding, reports: fifo::Receiver<LossReport>) {
        self.reports = reports;
        self.binding = binding;
        self.through.fill(0);
        self.earliest = None;
        self.input_loss = None;
    }

    pub(super) fn certified(&mut self, armed: QpcTick, cut: QpcTick) -> QpcTick {
        let proven = QpcTick(self.least()).max(armed);
        cut.min(proven).min(self.cut().map_or(proven, |report| report.before))
            .min(self.input_loss.map_or(proven, |loss| loss.before))
    }

    fn least(&mut self) -> i64 {
        for (input, through) in self.inputs.iter_mut().zip(&mut self.through) {
            if let Ok((visit, at)) = input.try_recv() && visit == self.binding {
                *through = (*through).max(at.0);
            }
        }
        self.through.iter().copied().min().unwrap_or(0)
    }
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
    pub(super) focus: BoundFocus,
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
    stop: Arc<Cancellation>,
    delivered: [fifo::Sender<Watermark>; STREAMS],
    phase: AtomicState<Phase>,
    lower_qpc: AtomicI64,
    expires_qpc: AtomicI64,
    hook_revision: AtomicU64,
    scope_serial: Arc<AtomicU64>,
    paused_serial: AtomicU64,
    invalid_serial: AtomicU64,
    /// Latched when a token verification of the pinned target fails. Token
    /// facts are queried on prepare, renewal and egress batch boundaries;
    /// per-record checks read this result (E3).
    token_failed: AtomicBool,
}

/// Sent by the context owner on each binding change. The reader can
/// interrupt the grant without reading or mutating its focus state.
pub(super) struct UrgentTarget {
    pub(super) binding: VisitBinding,
    serial: u64,
    current: Arc<AtomicU64>,
    pub(super) stop: Arc<Cancellation>,
}

impl UrgentTarget {
    pub(super) fn revoke(&self, binding: VisitBinding) -> bool {
        if binding != self.binding || self.current.compare_exchange(self.serial, 0, AcqRel, Acquire).is_err() {
            return false;
        }
        self.stop.cancel();
        true
    }
}

impl Grant {
    pub(super) fn prepare(request: GrantRequest, lease: Lease, session: Arc<Session>, observed: Snapshot, delivered: ProgressSenders) -> Result<(Arc<Self>, BoundFocus)> {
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
        let target = Target::prove(observed.foreground.ok_or(Failure::TargetChanged)?, &request.foreground, &session.peer)?;
        if !observed.binds(request.visit, target.window) { return Err(Failure::TargetChanged); }
        // D-9 A: the collector's independent proof of the approval key. It
        // canonicalizes the live process's own image, never a supplied path.
        let image = String::from_utf16(&target.process.win32_image()?).map_err(|_| Failure::TargetAccess)?;
        let canonical = screen_fix_native_observation::identity::canonical_image(&image).ok_or(Failure::TargetAccess)?;
        if canonical != request.foreground.approval.as_str() {
            return Err(Failure::TargetAccess);
        }
        let expires_qpc = AtomicI64::new(request.expires_qpc.0);
        let hook_revision = AtomicU64::new(request.visit.focus_revision);
        let initial = BoundFocus::new(request.visit, None, 1, delivered.initial_reports)?;
        let grant = Arc::new(Self {
            target, expires_qpc, hook_revision, delivered: delivered.streams, armed_qpc: qpc()?, session,
            stop: Arc::new(Cancellation::new()?), phase: AtomicState::new(Phase::Preparing), lower_qpc: AtomicI64::new(0),
            scope_serial: Arc::new(AtomicU64::new(1)), paused_serial: AtomicU64::new(0), invalid_serial: AtomicU64::new(0), token_failed: AtomicBool::new(false),
        });
        grant.check_focus(initial.native)?;
        Ok((grant, initial))
    }

    pub(super) fn session(&self) -> &Session { &self.session }

    pub(super) fn target(&self) -> &Target { &self.target }

    /// The QPC sampled when the grant was prepared. No evidence of the grant
    /// is certified before it.
    pub(super) fn armed_qpc(&self) -> QpcTick { self.armed_qpc }

    /// The event signalled when the grant is revoked.
    pub(super) fn urgent_target(&self, binding: VisitBinding) -> UrgentTarget {
        UrgentTarget { binding, serial: self.scope_serial(), current: self.scope_serial.clone(), stop: self.stop.clone() }
    }

    pub(super) fn cancellation(&self) -> &Cancellation { &self.stop }

    pub(super) fn stop_event(&self) -> &Handle { self.stop.handle() }

    pub(super) fn qualify_egress(&self, focus: &BoundFocus, held: bool) -> bool {
        let visit = focus.visit;
        let abort = &focus.abort;
        if self.stopped() || abort.check().is_err() { return false; }
        let checked = self.read_open_focus(held, focus.native);
        if matches!(checked, Err(Failure::TargetChanged | Failure::TokenIdentity(_) | Failure::ProcessIdentity))
            && !self.session.witness.dirty()
            && let Ok(now) = qpc()
            && self.binding_live(now)
        {
            self.mark_uncertain(focus);
        }
        checked.is_ok() && self.witnessed_at(visit, abort).is_some()
    }

    pub(super) fn native_focus(&self) -> Option<FocusAtReceipt> {
        let current = self.target.window;
        let proof = screen_fix_native_observation::identity::WindowProcess {
            window: current.window, process: self.target.process.instance(), thread: current.thread,
        };
        screen_fix_native_observation::windows::FocusSnapshot::read(proof).map(|snapshot| snapshot.focus)
    }

    fn binding_live(&self, now: QpcTick) -> bool {
        self.phase.load() != Phase::Closed
            && self.scope_serial() > self.invalid_serial.load(Acquire)
            && now.0 < self.expires_qpc.load(Acquire)
            && self.session.lifetime.witness_healthy(now)
            && self.session.witness.revision() == self.hook_revision.load(Acquire)
    }

    pub(super) fn owner_loss(&self, now: QpcTick, history: &super::witness::History, progress: &mut DeliveredProgress) -> Option<Cut> {
        let reported = progress.cut();
        let expiry = QpcTick(self.expires_qpc.load(Acquire));
        let expired = (now >= expiry).then_some(Cut { reason: Revocation::Expired, before: expiry });
        let witnessed = match history.loss_since(progress.binding(), self.target.window) {
            Ok(cut) if self.session.lifetime.witness_healthy(now) => cut.map(|cut| Cut {
                reason: cut.reason, before: cut.before.min(now).max(self.armed_qpc),
            }),
            _ => Some(Cut { reason: Revocation::WitnessLost, before: self.armed_qpc }),
        };
        // The reason selects suspend versus close. Coverage ends at the
        // earliest known boundary, even when another reason takes priority.
        let reason = reported.or(expired).or(witnessed)?.reason;
        let before = [reported, expired, witnessed].into_iter().flatten().map(|cut| cut.before).min()?;
        Some(Cut { reason, before })
    }

    /// The scope check. A detailed check also proves the target binding and
    /// native focus, then repeats the scope check.
    pub(super) fn check_focus(&self, expected: Option<FocusAtReceipt>) -> Result<QpcTick> {
        self.check_scope()?;
        self.check_target(expected)?;
        self.check_scope()
    }

    fn check_scope(&self) -> Result<QpcTick> {
        let now = qpc()?;
        self.session.stop.check()?;
        self.stop.check()?;
        self.session.lifetime.check(now)?;
        if self.session.witness.dirty() { return Err(Failure::ScopeClosed); }
        if !self.binding_live(now) || Foreground::read() != Some(self.target.window) {
            return Err(Failure::TargetChanged);
        }
        Ok(now)
    }

    fn check_target(&self, expected: Option<FocusAtReceipt>) -> Result<()> {
        if self.token_failed.load(Acquire) { return Err(Failure::TargetChanged); }
        self.target.bound()?;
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
        self.check_scope()?;
        if !self.session.approved.contains(&claim.approval) {
            return Err(Failure::TargetAccess);
        }
        let target = Target::prove(local, claim, &self.session.peer)?;
        self.check_scope()?;
        Ok(target)
    }

    pub(super) fn observe_readiness_focus(&self) -> Result<FocusAtReceipt> {
        self.check_focus(None)?;
        let native = self.native_focus().ok_or(Failure::TargetChanged)?;
        self.check_focus(Some(native))?;
        Ok(native)
    }

    pub(super) fn arm(&self, focus: &BoundFocus) -> Result<()> {
        self.check_focus(focus.native)?;
        self.transition(Phase::Preparing, Phase::Armed)
    }

    pub(super) fn suspend_focus(&self, bound: &BoundFocus) -> Result<bool> {
        if self.phase.load() == Phase::Suspended { return Ok(false); }
        self.transition(Phase::Active, Phase::Suspended)?;
        bound.abort.cancel();
        Ok(true)
    }

    pub(super) fn refresh_focus(
        &self, bound: &BoundFocus, next: VisitBinding, lease: Lease, view: Snapshot, progress: &mut DeliveredProgress,
    ) -> Result<(FocusAtReceipt, QpcTick, BoundFocus)> {
        let previous = bound.visit;
        if self.phase.load() != Phase::Suspended || next != (VisitBinding { focus_generation: next.focus_generation, focus_revision: next.focus_revision, ..previous })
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
        if !view.binds(next, self.target.window) { return Err(Failure::TargetChanged); }
        let native = self.native_focus().ok_or(Failure::TargetChanged)?;
        let now = qpc()?;
        if now >= QpcTick(self.expires_qpc.load(Acquire)) || view.observed > now {
            return Err(Failure::TargetChanged);
        }
        if progress.binding() != previous || session.witness.dirty() || session.witness.revision() != next.focus_revision {
            return Err(Failure::TargetChanged);
        }
        let opened = self.replace_binding(progress, bound, next, Some(native), Phase::Suspended)?;
        self.lower_qpc.store(now.0, Release);
        self.hook_revision.store(next.focus_revision, Release);
        Ok((native, now, opened))
    }

    pub(super) fn activate(&self, command: Activation, lease: Lease, focus: &BoundFocus) -> Result<QpcTick> {
        self.verify_token()?;
        let now = self.check_focus(focus.native)?;
        if lease.epoch != Some(command.visit.epoch)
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
    pub(super) fn read_open_focus(&self, held: bool, expected: Option<FocusAtReceipt>) -> Result<QpcTick> {
        self.read_scope(held)?;
        self.check_target(expected)?;
        self.check_scope()
    }

    fn read_scope(&self, held: bool) -> Result<QpcTick> {
        let phase = self.phase.load();
        if phase != Phase::Active && !(held && phase == Phase::Opening) {
            return Err(Failure::TargetChanged);
        }
        let now = self.check_scope()?;
        if self.input_paused() { return Err(Failure::ScopeClosed); }
        Ok(now)
    }

    pub(super) fn opening(&self) -> bool { self.phase.load() == Phase::Opening }

    pub(super) fn finish_opening(&self, sample: QpcTick, focus: &BoundFocus) -> Result<()> {
        let floor = self.read_floor(true)?;
        if sample < floor || sample > self.check_focus(focus.native)? || self.phase.load() != Phase::Opening {
            return Err(Failure::TargetChanged);
        }
        self.lower_qpc.store(sample.0, Release);
        self.transition(Phase::Opening, Phase::Active)
    }

    pub(super) fn renew(&self, lease: Lease, focus: &BoundFocus, history: &super::witness::History, progress: &mut DeliveredProgress) -> Result<()> {
        if lease.epoch.is_some_and(|epoch| epoch != progress.binding().epoch)
            || self.phase.load().activated() && lease.epoch != Some(progress.binding().epoch)
        {
            return Err(Failure::TargetChanged);
        }
        let now = qpc()?;
        if self.phase.load() == Phase::Suspended {
            if self.owner_loss(now, history, progress).is_some_and(|cut| cut.reason != Revocation::Focus) {
                return Err(Failure::TargetChanged);
            }
            self.target.bound()?;
        } else {
            self.check_focus(focus.native)?;
        }
        self.verify_token()?;
        let bound = self.session.lifetime.after(lease.controller_qpc.min(lease.pump_qpc), LEASE)?;
        if bound <= now { return Err(Failure::LeaseExpired); }
        self.expires_qpc.store(bound.0, Release);
        Ok(())
    }

    pub(super) fn hook_open(&self) -> bool {
        let session = &self.session;
        self.phase.load() == Phase::Active && !self.input_paused()
            && self.scope_serial() > self.invalid_serial.load(Acquire)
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

    fn input_paused(&self) -> bool {
        self.scope_serial() <= self.paused_serial.load(Acquire)
    }

    fn replace_binding(&self, progress: &mut DeliveredProgress, bound: &BoundFocus, next: VisitBinding, native: Option<FocusAtReceipt>, from: Phase) -> Result<BoundFocus> {
        let serial = NonZeroU64::new(self.scope_serial()).ok_or(Failure::ScopeClosed)?.get();
        let next_serial = serial.checked_add(1).ok_or(Failure::Supervisor)?;
        let (send, receive) = ReportSender::channel(&progress.wake);
        let opened = BoundFocus::new(next, native, next_serial, send)?;
        if serial != bound.serial { return Err(Failure::TargetChanged); }
        bound.reports.retire()?;
        bound.abort.cancel();
        self.transition(from, Phase::Opening)?;
        self.scope_serial.compare_exchange(serial, next_serial, AcqRel, Acquire).map_err(|_| Failure::ScopeClosed)?;
        progress.rebind(next, receive);
        Ok(opened)
    }

    pub(super) fn input_loss(&self, bound: &BoundFocus, loss: InputLoss) {
        if self.phase.load() == Phase::Active && self.scope_serial() == bound.serial && bound.abort.check().is_ok()
            && bound.reports.send(LossReport::Input(loss))
        {
            self.paused_serial.fetch_max(bound.serial, AcqRel);
            bound.abort.cancel();
        }
    }

    pub(super) fn reopen_input(&self, bound: &BoundFocus, progress: &mut DeliveredProgress) -> Result<Option<Reopened>> {
        if self.phase.load() != Phase::Active || !self.input_paused() { return Ok(None); }
        let now = self.check_focus(bound.native)?;
        progress.receive_losses();
        if progress.earliest.is_some() { return Err(Failure::TargetChanged); }
        let Some(loss) = progress.input_loss else { return Ok(None); };
        let previous = bound.visit;
        let revision = previous.resync_revision.get().checked_add(1).and_then(NonZeroU64::new).ok_or(Failure::Supervisor)?;
        let next = VisitBinding { resync_revision: revision, ..previous };
        let opened = self.replace_binding(progress, bound, next, bound.native, Phase::Active)?;
        self.lower_qpc.store(now.0, Release);
        Ok(Some(Reopened { focus: opened, previous, visit: next, loss, resync_after_qpc: now }))
    }

    pub(super) fn essential_stalled(&self, now: QpcTick, progress: &mut DeliveredProgress) -> Result<bool> {
        if self.phase.load() != Phase::Active || self.input_paused() {
            return Ok(false);
        }
        let floor = self.lower_qpc.load(Acquire);
        let least = progress.least().max(floor);
        Ok(now.0.saturating_sub(least) >= self.session.lifetime.ticks(ESSENTIAL_PROGRESS)?)
    }

    pub(super) fn input_progress(&self, focus: &BoundFocus, progress: screen_fix_protocol::ipc::ProducerProgress, published: &mut PublishedProgress) {
        let index = progress.producer.index();
        self.credit(focus, progress.before_qpc, index, published);
    }

    pub(super) fn context_progress(&self, focus: &BoundFocus, before_qpc: QpcTick, published: &mut PublishedProgress) {
        self.credit(focus, before_qpc, CONTEXT, published);
    }

    fn credit(&self, focus: &BoundFocus, before: QpcTick, stream: usize, published: &mut PublishedProgress) {
        // A completed write can belong to a closed visit. Qualification is a
        // separate operation, after a fresh witness and exact binding check.
        let visit = focus.visit;
        let Ok(now) = self.check_focus(focus.native) else { return };
        let session = &self.session;
        let Some(observed) = session.witness.observed_at(visit.focus_revision) else { return };
        if focus.abort.check().is_ok()
            && self.phase.load() == Phase::Active && !session.witness.dirty() && session.witness.revision() == visit.focus_revision
            && session.lifetime.check(now).is_ok()
        {
            let through = before.min(now).min(observed);
            if published[stream].is_none_or(|(binding, old)| binding != visit || through > old) {
                self.delivered[stream].send((visit, through));
                published[stream] = Some((visit, through));
            }
        }
    }

    pub(super) fn mark_uncertain(&self, bound: &BoundFocus) {
        self.invalidate(bound, LossReport::Uncertain(Cut { reason: Revocation::WitnessLost, before: self.armed_qpc }));
    }

    pub(super) fn late_notice(&self, bound: &BoundFocus, before: QpcTick) {
        self.invalidate(bound, LossReport::Late(Cut { reason: Revocation::LateNotice, before }));
    }

    fn invalidate(&self, bound: &BoundFocus, report: LossReport) {
        if !bound.reports.send(report) { return; }
        self.invalid_serial.fetch_max(bound.serial, AcqRel);
        bound.abort.cancel();
    }

    pub(super) fn witnessed_at(&self, visit: VisitBinding, abort: &Cancellation) -> Option<QpcTick> {
        let witness = &self.session.witness;
        if witness.dirty() || abort.check().is_err() { return None; }
        witness.observed_at(visit.focus_revision)
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.check().is_err() || self.session.stop.check().is_err()
    }

    pub(super) fn revoke(&self) {
        self.scope_serial.store(0, Release);
        self.phase.store(Phase::Closed);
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

