use std::{
    collections::VecDeque,
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::{Acquire, Release}},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use screen_fix_native_observation::{
    LossSpan, fifo, hung, identity::{MetadataScrubber, WindowProcess}, ime,
    uia::{self, Client}, uia_commits::{CommitLossReason, CommitScope, Queue as Commits},
    windows::{FocusSnapshot, WindowMetadata, window_dpi},
};
use screen_fix_protocol::{
    QpcTick, RequestId,
    ipc::{FocusAtReceipt, elevated::{
        CommitEvidence, CommitText, ContextEvidence, FocusEvidence, HungEvidence,
        ImeState, PointBinding, Query, ReadBinding, ReadEvidence, ReadOutcome, ReadUnavailable, TextClassification,
        UiaEvidence, VisitBinding, WindowEvidence, WindowInstance,
        runtime::{ContextGap, ContextGapCause, IdentityClaim, Observation},
    }},
};

use crate::{deadline::{Cancellation, CLEANUP}, win::{Failure, Result}};
use super::{
    AtomicState, State, grant::Grant, outbox::{Outbox, Positions}, lifetime::{ProviderKind, qpc},
    timing::{IME_BUDGET, NATIVE_BUDGET, UIA_BUDGET}, witness::{Foreground, Target},
};

pub(super) const MAX_SEEN_WINDOWS: usize = 64;

#[derive(Default)]
struct SeenWindows(VecDeque<WindowProcess>);

impl SeenWindows {
    fn receive(&mut self, updates: &mut fifo::Receiver<WindowProcess>) {
        while let Ok(window) = updates.try_recv() {
            if self.0.back() == Some(&window) { continue; }
            self.0.retain(|old| old.window != window.window);
            if self.0.len() == MAX_SEEN_WINDOWS { self.0.pop_front(); }
            self.0.push_back(window);
        }
    }

    fn find(&self, window: WindowInstance) -> Option<WindowProcess> {
        self.0.iter().copied().find(|found| WindowInstance::from(*found) == window)
    }
}

/// Who resolves a pending read: its worker, its delivery after hand-off, or
/// the owner after the request deadline (E2). Exactly one result leaves.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadState {
    Running,
    HandedOff,
    Cancelled,
    CancelledDelivery,
    CancelledReturn,
    TimedOut,
    Returned,
}

impl State for ReadState {
    const ALL: &'static [Self] = &[Self::Running, Self::HandedOff, Self::Cancelled, Self::CancelledDelivery, Self::CancelledReturn, Self::TimedOut, Self::Returned];

    fn raw(self) -> u8 { self as u8 }
}

/// The one pending read each query kind can have.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Focus,
    Pointer,
    ImeFocus,
    ImeKey,
    Window,
    NativeFocus,
    Hung,
    ClipboardFence,
}

impl Slot {
    const ALL: [Self; 8] = [
        Self::Focus, Self::Pointer, Self::ImeFocus, Self::ImeKey,
        Self::Window, Self::NativeFocus, Self::Hung, Self::ClipboardFence,
    ];
    fn of(query: &Query) -> Option<Self> {
        Some(match query {
            Query::Focus { .. } => Self::Focus,
            Query::Pointer { .. } => Self::Pointer,
            Query::ImeFocus { .. } => Self::ImeFocus,
            Query::ImeKey { .. } => Self::ImeKey,
            Query::Window(_) => Self::Window,
            Query::NativeFocus(_) => Self::NativeFocus,
            Query::Hung(_) => Self::Hung,
            Query::ClipboardFence(_) => Self::ClipboardFence,
            Query::Held(_) => return None,
        })
    }

    const fn ime(self) -> bool { matches!(self, Self::ImeFocus | Self::ImeKey) }

    fn index(self) -> usize { self as usize }
}

#[derive(Clone)]
struct Pending {
    bound: super::grant::BoundFocus,
    read: ReadBinding,
    state: Arc<AtomicState<ReadState>>,
}


#[derive(Default)]
struct Proof {
    target: Option<Arc<Target>>,
    focus: Option<FocusAtReceipt>,
    point: Option<PointBinding>,
    automation: Option<(Arc<AtomicU64>, u64)>,
}

pub(super) enum Delivery {
    Read(ReadDelivery),
    Commit(CommitDelivery),
}

pub(super) struct ReadDelivery {
    pending: Pending,
    proof: Proof,
}

pub(super) struct CommitDelivery {
    visit: VisitBinding,
    focus: FocusAtReceipt,
    revision: Arc<AtomicU64>,
    expected_revision: u64,
}

fn delivery_status(state: ReadState, at: QpcTick, deadline: QpcTick) -> Option<ReadUnavailable> {
    if state == ReadState::CancelledDelivery { Some(ReadUnavailable::Stale) }
    else if at >= deadline { Some(ReadUnavailable::TimedOut) }
    else { None }
}

impl Delivery {
    pub(super) fn gate(&self, grant: &Grant, abort: &Cancellation, record: &mut Observation) -> Result<QpcTick> {
        let Observation::Item { producer, position, evidence } = record else { return qpc(); };
        let completed;
        match self {
            Self::Read(read) => {
                let pending = &read.pending;
                let check = |at| delivery_status(pending.state.load(), at, pending.read.deadline_qpc);
                let started = qpc()?;
                let mut status = check(started);
                if status.is_none() {
                    // A native identity check may cross the request deadline
                    // or overlap cancellation. Do not query the target twice.
                    let valid = read.proof.check(grant, pending.read.target);
                    completed = qpc()?;
                    status = check(completed).or_else(|| (!valid).then_some(ReadUnavailable::Stale));
                } else {
                    completed = started;
                }
                if let Some(status) = status {
                    let (started_qpc, completed_qpc) = read_span(evidence);
                    *evidence = ContextEvidence::Rejected(ReadEvidence {
                        binding: read.pending.read, started_qpc, completed_qpc,
                        outcome: ReadOutcome::Unavailable(status),
                    });
                }
            }
            Self::Commit(commit) => {
                if abort.check().is_err() || commit.revision.load(Acquire) != commit.expected_revision
                    || grant.native_focus() != Some(commit.focus) || commit.focus.password_style != Some(false)
                {
                    let ContextEvidence::Commit(text) = evidence else { return Err(Failure::Protocol); };
                    *record = Observation::Gap(ContextGap {
                        visit: commit.visit, producer: *producer, cause: ContextGapCause::Stale,
                        first_position: *position, last_position: *position,
                        first_qpc: text.receipt_qpc, last_qpc: text.receipt_qpc,
                    });
                }
                completed = qpc()?;
            }
        }
        Ok(completed)
    }
}

impl Drop for ReadDelivery {
    fn drop(&mut self) {
        // A fast delivery can finish before the UIA worker arms its subscription.
        if !self.pending.state.transition(ReadState::HandedOff, ReadState::Returned) {
            self.pending.state.transition(ReadState::CancelledDelivery, ReadState::CancelledReturn);
        }
    }
}

impl Proof {
    fn check(&self, grant: &Grant, intended: WindowInstance) -> bool {
        self.target.as_ref().is_none_or(|target| target.recheck(&grant.session().peer).is_ok())
            && self.focus.is_none_or(|focus| grant.native_focus() == Some(focus))
            && self.point.is_none_or(|point| uia::window_at(point.point).is_some_and(|hit| {
                WindowInstance::from(hit) == intended && uia::window_root(hit).map(WindowInstance::from) == Some(point.root)
            }))
            && self.automation.as_ref().is_none_or(|(revision, expected)| revision.load(Acquire) == *expected)
    }
}

/// The start and completion times of a read's evidence; evidence that
/// answers no read has neither.
fn read_span(evidence: &ContextEvidence) -> (Option<QpcTick>, Option<QpcTick>) {
    fn span<T>(read: &ReadEvidence<T>) -> (Option<QpcTick>, Option<QpcTick>) {
        (read.started_qpc, read.completed_qpc)
    }
    match evidence {
        ContextEvidence::Window(read) => span(read),
        ContextEvidence::NativeFocus(read) => span(read),
        ContextEvidence::HungRead(read) => span(read),
        ContextEvidence::Held(read) => span(read),
        ContextEvidence::FocusUia(read) | ContextEvidence::PointerUia { read, .. } => span(read),
        ContextEvidence::ImeFocus(read) | ContextEvidence::ImeKey { read, .. } => span(read),
        ContextEvidence::ClipboardFence(read) | ContextEvidence::Rejected(read) => span(read),
        ContextEvidence::Notice(_) | ContextEvidence::Commit(_) => (None, None),
    }
}

struct Job {
    known_window: Option<WindowProcess>,
    query: Query,
    secondary: Option<IdentityClaim>,
    pending: Pending,
}

impl Drop for Job {
    fn drop(&mut self) {
        // A handed-off read remains live until its delivery is dropped.
        let state = &self.pending.state;
        if !state.transition(ReadState::Running, ReadState::Returned)
            && !state.transition(ReadState::Cancelled, ReadState::Returned) {
            state.transition(ReadState::TimedOut, ReadState::Returned);
        }
    }
}

pub(super) struct Owners {
    uia_wake: Arc<fifo::Wake>,
    uia: fifo::Sender<Job>,
    ime: fifo::Sender<Job>,
    pending: [Option<Pending>; Slot::ALL.len()],
    workers: [JoinHandle<Result<()>>; 2],
    seen: SeenWindows,
    updates: fifo::Receiver<WindowProcess>,
}

impl Owners {
    pub(super) fn start(grant: &Arc<Grant>, send: Outbox, updates: fifo::Receiver<WindowProcess>) -> Result<Self> {
        let uia_wake = Arc::new(fifo::Wake::default());
        let (uia, uia_in) = fifo::channel(uia_wake.clone());
        let reader = uia_wake.clone();
        let (ime, ime_in) = fifo::channel(Default::default());
        let common = Worker { grant: Arc::clone(grant), send };
        let uia_service = common.clone();
        let ui_worker = thread::Builder::new().name("elevated-context-uia".into())
            .spawn(move || uia_service.run_uia(uia_in, reader)).map_err(|_| Failure::Supervisor)?;
        let ime_worker = match thread::Builder::new().name("elevated-context-ime".into())
            .spawn(move || common.run_ime(ime_in))
        {
            Ok(worker) => worker,
            Err(_) => {
                // Preserve the spawn failure after revoking and joining the UIA worker.
                let _ = grant.abandon(|| { uia.close(); let _ = ui_worker.join(); });
                return Err(Failure::Supervisor);
            }
        };
        Ok(Self { uia_wake, uia, ime, pending: std::array::from_fn(|_| None), workers: [ui_worker, ime_worker], seen: SeenWindows::default(), updates })
    }

    pub(super) fn focus_changed(&self) { self.uia_wake.publish(); }

    pub(super) fn ended(&self) -> bool { self.workers.iter().any(JoinHandle::is_finished) }

    pub(super) fn stop(self) -> Result<()> {
        // Both normal teardown and failed preparation revoke before joining.
        self.ime.close();
        self.uia.close();
        let [uia, ime] = self.workers;
        let uia = uia.join().map_err(|_| Failure::Supervisor).and_then(|result| result);
        let ime = ime.join().map_err(|_| Failure::Supervisor).and_then(|result| result);
        uia.and(ime)
    }

    pub(super) fn submit(&mut self, query: Query, secondary: Option<IdentityClaim>, focus: &super::grant::BoundFocus) -> Result<()> {
        let read = query.binding();
        let slot = Slot::of(&query).ok_or(Failure::Protocol)?;
        let pending = &mut self.pending;
        // A call still running past its request deadline blocks its provider
        // kind until it returns (E2).
        let blocked = Slot::ALL.iter().zip(pending.iter()).any(|(kind, item)| item.as_ref().is_some_and(|item| {
            kind.ime() == slot.ime() && item.state.load() == ReadState::TimedOut
        }));
        // Request ids strictly increase per visit (`Owner::query`), so an
        // occupied slot is the only conflict.
        if blocked || pending[slot.index()].as_ref().is_some_and(|item| !matches!(item.state.load(), ReadState::Returned | ReadState::CancelledReturn)) {
            return Err(Failure::Busy);
        }
        let current = Pending {
            bound: focus.clone(), read, state: Arc::new(AtomicState::new(ReadState::Running)),
        };
        pending[slot.index()] = Some(current.clone());
        let lane = if slot.ime() { &self.ime } else { &self.uia };
        let known_window = if matches!(query, Query::Window(_) | Query::Hung(_)) {
            self.seen.receive(&mut self.updates);
            self.seen.find(read.target)
        } else { None };
        if matches!(lane.send_counted(Job { known_window, query, secondary, pending: current }, |_| ()), fifo::Delivery::Closed) {
            // The worker has exited; the owner decides whether the grant
            // was revoked meanwhile.
            pending[slot.index()] = None;
            return Err(Failure::Transport);
        }
        Ok(())
    }

    /// Resolves every read still unresolved at its request deadline as timed
    /// out (E2). The worker discards its late return, and the slot stays
    /// occupied until the call actually returns.
    pub(super) fn expire(&mut self, now: QpcTick) -> Vec<ReadBinding> {
        self.seen.receive(&mut self.updates);
        let mut expired = Vec::new();
        for entry in &mut self.pending {
            let Some(item) = entry else { continue };
            if matches!(item.state.load(), ReadState::Returned | ReadState::CancelledReturn) {
                *entry = None;
            } else if item.read.deadline_qpc <= now
                && (item.state.transition(ReadState::Running, ReadState::TimedOut)
                    || item.state.transition(ReadState::Cancelled, ReadState::TimedOut))
            {
                expired.push(item.read);
            }
        }
        expired
    }

    // Owners is created for exactly one visit. The dispatcher has already
    // matched that visit, whose request numbers are strictly increasing.
    pub(super) fn cancel(&self, request: RequestId) {
        if let Some(found) = self.pending.iter().flatten().find(|item| item.read.request == request) {
            cancel_read(&found.state);
        }
    }
}

// Delivery may have returned before the focus worker finishes arming
// commits. Preserve cancellation through that existing E2/E3 boundary.
fn cancel_read(state: &AtomicState<ReadState>) {
    use ReadState::*;
    if !state.transition(Running, Cancelled) && !state.transition(HandedOff, CancelledDelivery) {
        state.transition(Returned, CancelledReturn);
    }
}

#[derive(Clone)]
struct Worker {
    grant: Arc<Grant>,
    send: Outbox,
}

impl Worker {
    fn run_uia(&self, mut queue: fifo::Receiver<Job>, wake: Arc<fifo::Wake>) -> Result<()> {
        queue.bind();
        let mut uia = Uia::new(wake);
        let mut positions = Positions::default();
        let scrubber = MetadataScrubber::new();
        let result = (|| {
            while !self.grant.stopped() {
                self.commits(&mut uia)?;
                let Ok(job) = queue.try_recv() else {
                    if queue.is_closed() && queue.is_empty() { break; }
                    queue.wait(None);
                    continue;
                };
                self.read(&job, &mut uia, &scrubber, &mut positions)?;
            }
            Ok(())
        })();
        uia.subscriber.desired.store(0, Release);
        if let Some(client) = uia.client.take() {
            let lifetime = &self.grant.session().lifetime;
            let guard = lifetime.teardown(qpc()?)?;
            drop(client);
            let cleanup = qpc().and_then(|at| lifetime.provider_returned(&guard, at));
            return result.and(cleanup);
        }
        result
    }

    fn run_ime(&self, mut queue: fifo::Receiver<Job>) -> Result<()> {
        let mut positions = Positions::default();
        queue.bind();
        while !self.grant.stopped() {
            let Ok(job) = queue.try_recv() else {
                if queue.is_closed() && queue.is_empty() { break; }
                queue.wait(None);
                continue;
            };
            self.ime(&job, &mut positions)?;
        }
        Ok(())
    }

    fn live(&self, pending: &Pending) -> bool {
        matches!(pending.state.load(), ReadState::Running | ReadState::HandedOff | ReadState::Returned)
            && pending.bound.abort.check().is_ok()
            && self.grant.read_open_focus(false, pending.bound.native).is_ok_and(|now| now < pending.read.deadline_qpc)
    }

    fn read(&self, job: &Job, uia: &mut Uia, scrubber: &MetadataScrubber, positions: &mut Positions) -> Result<()> {
        if job.pending.state.load() != ReadState::Running || job.pending.bound.abort.check().is_err()
            || self.grant.read_floor(false).is_err() { return Ok(()) }
        match job.query {
            Query::Focus { expected, .. } => self.uia(job, uia, scrubber, positions, Some(expected)),
            Query::Pointer { .. } => self.uia(job, uia, scrubber, positions, None),
            Query::NativeFocus(_)
            | Query::Window(_)
            | Query::Hung(_)
            | Query::ClipboardFence(_) => self.native(job, uia, scrubber),
            _ => Err(Failure::Protocol),
        }
    }

    fn uia(&self, job: &Job, uia: &mut Uia, scrubber: &MetadataScrubber, positions: &mut Positions, expected: Option<FocusAtReceipt>) -> Result<()> {
        let read = job.pending.read;
        let now = qpc()?;
        let build = |evidence: ReadEvidence<UiaEvidence>| match job.query {
            Query::Pointer { point, .. } => ContextEvidence::PointerUia { point, read: evidence },
            _ => ContextEvidence::FocusUia(evidence),
        };
        let mut send_error = |reason| self.publish_item(job, build(unavailable(read, now, reason)),
            Proof::default(), Some(positions)).map(|_| ());
        if !self.live(&job.pending) {
            return send_error(ReadUnavailable::TimedOut);
        }
        let (window, secondary, focus, query) = match self.uia_query(job, expected) {
            Ok(bound) => bound,
            // An unapproved or unverifiable element is outside the approval.
            Err(Failure::TargetAccess | Failure::TokenIdentity(_) | Failure::ProcessIdentity) =>
                return send_error(ReadUnavailable::OutsideApproval),
            Err(Failure::TargetChanged | Failure::ScopeClosed | Failure::LeaseExpired | Failure::Cancelled
                | Failure::PeerExited) => return send_error(ReadUnavailable::Stale),
            Err(error) => return Err(error),
        };
        let Some(limited) = self.deadline(read, UIA_BUDGET)? else {
            return send_error(ReadUnavailable::TimedOut);
        };
        let Some(call) = self.call(ProviderKind::Read, limited.0) else {
            return send_error(ReadUnavailable::TimedOut);
        };
        if expected.is_some() {
            // A new focus read replaces the subscription; its pending commits
            // and losses are delivered or counted first (E3).
            self.commits(uia)?;
        }
        let expected_revision = uia.revision.load(Acquire);
        let invalid = |_: uia::Request| {
            let current = self.live(&job.pending) && (expected.is_none() || uia.revision.load(Acquire) == expected_revision)
                && secondary.as_ref().is_none_or(|target| target.recheck(&self.grant.session().peer).is_ok())
                && expected.is_none_or(|expected| FocusSnapshot::read(window).is_some_and(|now| now.focus == expected));
            (!current).then_some(ReadUnavailable::Stale)
        };
        if uia.client.is_none() {
            uia.client = Client::open_scoped(Arc::clone(&uia.revision), uia.wake.clone()).ok();
            self.grant.session().lifetime.provider_returned(&call, qpc()?)?;
        }
        let Some(client) = uia.client.as_mut() else { return send_error(ReadUnavailable::Unavailable) };
        let native = uia::Request {
            id: read.request, generation: read.visit.focus_generation, focus_revision: expected_revision,
            expires: limited.1, query,
        };
        if invalid(native).is_some() {
            self.grant.session().lifetime.provider_returned(&call, qpc()?)?;
            return send_error(ReadUnavailable::Stale);
        }
        if expected.is_some() {
            uia.subscriber.drop_subscription();
            client.clear_subscription();
        }
        let result = client.read(native, scrubber, &invalid);
        self.grant.session().lifetime.provider_returned(&call, result.completed.ok_or(Failure::Supervisor)?)?;
        let (started, completed) = (result.started, result.completed);
        let (outcome, editable) = uia_outcome(result, read, window, focus, || invalid(native).is_some())?;
        let returned = self.publish_item(job, build(ReadEvidence {
            binding: read, started_qpc: started, completed_qpc: completed, outcome,
        }), Proof {
            target: secondary.clone(), focus: expected,
            point: match job.query { Query::Pointer { point, .. } => Some(point), _ => None },
            automation: expected.map(|_| (Arc::clone(&uia.revision), expected_revision)),
        }, Some(positions))?;
        if editable && returned && let Some(focus) = focus {
            let subscription = Subscription { bound: job.pending.bound.clone(), read, focus: focus.focus, revision: expected_revision };
            uia.subscriber.arm_commits(subscription, completed);
            let scope = self.commit_scope(window, focus.focus, job.pending.bound.abort.clone(), Arc::clone(&uia.revision), expected_revision);
            client.finish_scoped_read(true, &invalid, &uia.subscriber.desired, &uia.revision, &uia.commits, Some(scope));
            // Subscription registration can block after the read was published.
            self.grant.session().lifetime.provider_returned(&call, qpc()?)?;
        }
        Ok(())
    }

    fn uia_query(
        &self, job: &Job, expected: Option<FocusAtReceipt>,
    ) -> Result<(WindowProcess, Option<Arc<Target>>, Option<FocusSnapshot>, uia::Query)> {
        let read = job.pending.read;
        if let Query::Pointer { point, .. } = job.query {
            if point.action_qpc.is_some_and(|action| {
                    self.grant.read_floor(false).map_or(true, |floor| action <= floor) || action > read.requested_qpc
                }) {
                return Err(Failure::TargetChanged);
            }
            let window = uia::window_at(point.point).ok_or(Failure::TargetChanged)?;
            let root = uia::window_root(window).filter(|root| WindowInstance::from(*root) == point.root)
                .ok_or(Failure::TargetChanged)?;
            let secondary = self.resolve(window, job)?;
            return Ok((window, secondary, None, uia::Query::Pointer { point: point.point, window, root }));
        }
        let window = job.pending.read.visit.foreground.into();
        if read.target != WindowInstance::from(window) || job.secondary.is_some() {
            return Err(Failure::TargetChanged);
        }
        let focus = FocusSnapshot::read(window).filter(|read| Some(read.focus) == expected)
            .ok_or(Failure::TargetChanged)?;
        Ok((window, None, Some(focus), uia::Query::Focus { foreground: window, native: Some(focus) }))
    }

    fn native(&self, job: &Job, uia: &mut Uia, scrubber: &MetadataScrubber) -> Result<()> {
        let read = job.pending.read;
        let start = qpc()?;
        let limited = self.deadline(read, NATIVE_BUDGET).ok().flatten();
        let call = limited.and_then(|(until, _)| self.call(ProviderKind::Read, until));
        let window = job.pending.read.visit.foreground.into();
        let live = self.live(&job.pending) && call.is_some();
        let details = if live && read.target == WindowInstance::from(window) && job.secondary.is_none() {
            Some((window, None))
        } else if live && matches!(job.query, Query::Window(_) | Query::Hung(_)) {
            job.known_window.and_then(|local| self.resolve(local, job).ok().map(|target| (local, target)))
        } else { None };
        let post = || self.live(&job.pending) && details.as_ref().is_some_and(|(local, target)| {
            WindowProcess::read(local.hwnd()) == Some(*local)
                && target.as_ref().is_none_or(|target| target.recheck(&self.grant.session().peer).is_ok())
        });
        let outcome = match job.query {
            Query::NativeFocus(_) => {
                let snapshot = details.as_ref().filter(|_| post()).and_then(|(window, _)| FocusSnapshot::read(*window));
                ContextEvidence::NativeFocus(observed(read, start, snapshot.filter(|snapshot| post()
                    && self.grant.native_focus() == Some(snapshot.focus)).map(FocusEvidence::from))?)
            }
            Query::Window(_) => {
                let metadata = details.as_ref().filter(|_| post()).and_then(|(window, _)| WindowMetadata::read(*window, scrubber));
                let value = metadata.filter(|_| post()).and_then(|value| WindowEvidence::try_from(value).ok());
                ContextEvidence::Window(observed(read, start, value)?)
            }
            Query::Hung(_) => {
                let info = details.as_ref().filter(|_| post()).map(|(window, _)| HungEvidence {
                    window: (*window).into(), direct: hung::is_hung(window.hwnd().0), ghost: hung::is_ghost(window.hwnd().0),
                });
                ContextEvidence::HungRead(observed(read, start, info.filter(|_| post()))?)
            }
            Query::ClipboardFence(_) => {
                let editable = limited.is_some_and(|(_, expires)| {
                    post() && self.editable_fence(job, uia, window, expires) && post()
                });
                ContextEvidence::ClipboardFence(observed(read, start, editable.then_some(()))?)
            }
            _ => return Err(Failure::Protocol),
        };
        if let Some(call) = &call {
            // observed() already sampled the return. Do not charge publication
            // or construction of the outgoing proof to this native read.
            let (_, completed) = read_span(&outcome);
            self.grant.session().lifetime.provider_returned(call, completed.ok_or(Failure::Supervisor)?)?;
        }
        let clipboard = match job.query {
            Query::ClipboardFence(_) => uia.subscriber.editable.map(|(_, focus, revision)| (focus, revision)),
            _ => None,
        };
        let proof = Proof {
            target: details.and_then(|(_, target)| target),
            focus: match &outcome {
                ContextEvidence::NativeFocus(evidence) => match &evidence.outcome {
                    ReadOutcome::Observed(snapshot) => Some(snapshot.focus),
                    ReadOutcome::Unavailable(_) => None,
                },
                _ => clipboard.map(|(focus, _)| focus),
            },
            automation: clipboard.map(|(_, revision)| (Arc::clone(&uia.revision), revision)),
            point: None,
        };
        self.publish_item(job, outcome, proof, None).map(|_| ())
    }

    fn editable_fence(&self, job: &Job, uia: &mut Uia, window: WindowProcess, expires: Instant) -> bool {
        let read = job.pending.read;
        let Some((visit, expected, revision)) = uia.subscriber.editable else { return false; };
        if visit != read.visit || !self.safe_focus(window, expected) { return false; }
        let Some(focus) = FocusSnapshot::read(window).filter(|focus| focus.focus == expected) else { return false; };
        let current_revision = &uia.revision;
        let invalid = |_: uia::Request| {
            (!self.live(&job.pending) || current_revision.load(Acquire) != revision || !self.safe_focus(window, expected))
                .then_some(ReadUnavailable::Stale)
        };
        let request = uia::Request { id: read.request, generation: visit.focus_generation, focus_revision: revision,
            expires, query: uia::Query::Focus { foreground: window, native: Some(focus) } };
        uia.client.as_mut().is_some_and(|client| client.editable_focus(request, &invalid)) && invalid(request).is_none()
    }

    fn ime(&self, job: &Job, positions: &mut Positions) -> Result<()> {
        let (expected, key) = match job.query {
            Query::ImeFocus { expected, .. } => (expected, None),
            Query::ImeKey { expected, key, key_qpc, .. } => (expected, Some((key, key_qpc))),
            _ => return Err(Failure::Protocol),
        };
        let mut value = None;
        let start = qpc()?;
        let read = job.pending.read;
        if self.live(&job.pending) && read.target == read.visit.foreground && job.secondary.is_none()
            && key.is_none_or(|(_, key_qpc)| self.grant.read_floor(false).is_ok_and(|floor| key_qpc > floor))
        {
            let foreground = read.visit.foreground.into();
            if let Some(focus) = FocusSnapshot::read(foreground).filter(|focus| focus.focus == expected)
                && let Ok(Some((until, expires))) = self.deadline(read, IME_BUDGET)
                && let Some(call) = self.call(ProviderKind::Ime, until)
            {
                let state = match ime::has_ime(Some(focus)) {
                    Some(true) => ime::read_scoped(foreground, Some(focus), expires, || self.live(&job.pending)),
                    Some(false) => ImeState::NotIme,
                    None => ImeState::Unknown,
                };
                self.grant.session().lifetime.provider_returned(&call, qpc()?)?;
                if self.live(&job.pending) { value = Some(state); }
            }
        }
        let read = observed(read, start, value)?;
        self.publish_item(job, match key {
            Some((key, key_qpc)) => ContextEvidence::ImeKey { key, key_qpc, read },
            None => ContextEvidence::ImeFocus(read),
        }, Proof { focus: Some(expected), ..Proof::default() }, Some(positions)).map(|_| ())
    }

    fn commits(&self, uia: &mut Uia) -> Result<()> {
        let Some(Subscription { read, focus, revision, bound }) = uia.subscriber.current.clone() else { return Ok(()) };
        let now = qpc()?;
        // Commit losses reach the Recorder per reason (E3).
        let lose = |positions: &mut Positions, cause, span: LossSpan| match NonZeroU64::new(span.count) {
            Some(count) => self.send.lost_commits(positions, &self.grant, &bound, cause, span.first, span.last, count),
            None => Ok(()),
        };
        for loss in uia.commits.take_loss() {
            lose(&mut uia.commit_positions, match loss.reason {
                CommitLossReason::Capacity => ContextGapCause::Overflow,
                CommitLossReason::TooLong => ContextGapCause::CommitTooLong,
                CommitLossReason::Parts => ContextGapCause::CommitParts,
                CommitLossReason::Rejected => ContextGapCause::CommitRejected,
                CommitLossReason::Stale => ContextGapCause::Stale,
            }, loss.span)?;
        }
        if !self.commit_current(read.visit.foreground.into(), &bound.abort, focus, &uia.revision, revision) {
            uia.subscriber.drop_subscription();
            for commit in uia.commits.take() {
                lose(&mut uia.commit_positions, ContextGapCause::Stale, LossSpan::at(commit.receipt))?;
            }
            if let Some(client) = uia.client.as_mut() {
                let lifetime = &self.grant.session().lifetime;
                let call = lifetime.teardown(now)?;
                client.clear_subscription();
                lifetime.provider_returned(&call, qpc()?)?;
            }
            return Ok(());
        }
        for commit in uia.commits.take() {
            if commit.generation != read.visit.focus_generation || commit.revision != revision
                || !self.commit_current(read.visit.foreground.into(), &bound.abort, focus, &uia.revision, revision)
            {
                lose(&mut uia.commit_positions, ContextGapCause::Stale, LossSpan::at(commit.receipt))?;
                continue;
            }
            let Ok(text) = CommitText::new(&commit.text) else {
                lose(&mut uia.commit_positions, ContextGapCause::CommitTooLong, LossSpan::at(commit.receipt))?;
                continue;
            };
            self.send.commit(&mut uia.commit_positions, &self.grant, &bound, CommitEvidence {
                binding: read, receipt_qpc: commit.receipt, text, valid: commit.valid,
            }, Delivery::Commit(CommitDelivery {
                visit: read.visit, focus, revision: Arc::clone(&uia.revision), expected_revision: revision,
            }))?;
        }
        Ok(())
    }

    fn commit_scope(
        &self, foreground: WindowProcess, focus: FocusAtReceipt, abort: Arc<Cancellation>,
        revision: Arc<AtomicU64>, expected: u64,
    ) -> CommitScope {
        let proof = self.clone();
        let sender_proof = self.clone();
        let sender_revision = Arc::clone(&revision);
        let sender_abort = abort.clone();
        CommitScope {
            check_sender: Arc::new(move |sender, receipt| {
                let lifetime = &sender_proof.grant.session().lifetime;
                let Ok(deadline) = lifetime.after(receipt, NATIVE_BUDGET) else { return false };
                let Some(_call) = lifetime.provider(ProviderKind::Callback, deadline) else { return false };
                sender_proof.commit_current(foreground, &sender_abort, focus, &sender_revision, expected)
                    && uia::commit_sender(sender, foreground)
                    && sender_proof.commit_current(foreground, &sender_abort, focus, &sender_revision, expected)
                    // A late return can fall between watchdog samples.
                    && qpc().is_ok_and(|now| now < deadline)
            }),
            is_current: Arc::new(move || proof.callback_current(&abort, &revision, expected)),
        }
    }

    fn callback_current(&self, abort: &Cancellation, revision: &AtomicU64, expected: u64) -> bool {
        revision.load(Acquire) == expected && self.grant.hook_open()
            && abort.check().is_ok()
    }

    fn commit_current(&self, foreground: WindowProcess, abort: &Cancellation, focus: FocusAtReceipt, revision: &AtomicU64, expected: u64) -> bool {
        abort.check().is_ok() && revision.load(Acquire) == expected
            && self.grant.read_open_focus(false, Some(focus)).is_ok() && self.safe_focus(foreground, focus)
    }

    fn safe_focus(&self, foreground: WindowProcess, focus: FocusAtReceipt) -> bool {
        FocusSnapshot::read(foreground).is_some_and(|current| {
            !current.hung && current.focus == focus && current.focus.password_style == Some(false)
        })
    }

    fn resolve(&self, local: WindowProcess, job: &Job) -> Result<Option<Arc<Target>>> {
        if job.pending.read.target != WindowInstance::from(local) {
            return Err(Failure::TargetChanged);
        }
        if local == job.pending.read.visit.foreground.into() && job.secondary.is_none() {
            return Ok(None);
        }
        let claim = job.secondary.as_ref().ok_or(Failure::TargetChanged)?;
        let actual = Foreground::of(local.hwnd().0).ok_or(Failure::TargetChanged)?;
        Ok(Some(Arc::new(self.grant.prove_other(actual, claim)?)))
    }

    /// Registers a provider call with the supervisor. Its slot deadline is
    /// the request deadline plus the cleanup bound (E2): a call returning in
    /// between is stale, one still running at the slot deadline defeats
    /// cancellation and the supervisor terminates the collector.
    fn call(&self, kind: ProviderKind, request: QpcTick) -> Option<super::lifetime::Provider<'_>> {
        let lifetime = &self.grant.session().lifetime;
        let slot = lifetime.after(request, CLEANUP).ok()?;
        lifetime.provider(kind, slot)
    }

    /// The provider call deadline: the request deadline capped by `cap`, as
    /// a QPC tick and an instant; `None` when no time remains.
    fn deadline(&self, read: ReadBinding, cap: Duration) -> Result<Option<(QpcTick, Instant)>> {
        let lifetime = &self.grant.session().lifetime;
        let start = qpc()?;
        let capped = read.deadline_qpc.min(lifetime.after(start, cap)?);
        let Some(remaining) = capped.0.checked_sub(start.0).filter(|value| *value > 0) else { return Ok(None) };
        Ok(Some((capped, lifetime.instant_of(remaining)?)))
    }

    fn publish_item(&self, job: &Job, result: ContextEvidence, proof: Proof, positions: Option<&mut Positions>) -> Result<bool> {
        let now = qpc()?;
        if job.pending.bound.abort.check().is_err()
            || !job.pending.state.transition(ReadState::Running, ReadState::HandedOff)
        {
            return Ok(false);
        }
        // A call returning past its request deadline is stale (E2).
        let result = if now >= job.pending.read.deadline_qpc {
            ContextEvidence::Rejected(unavailable(job.pending.read, now, ReadUnavailable::TimedOut))
        } else { result };
        let delivery = Delivery::Read(ReadDelivery {
            pending: job.pending.clone(), proof,
        });
        self.send.publish_checked(&self.grant, &job.pending.bound, result, delivery, positions)
    }
}

struct Uia {
    wake: Arc<fifo::Wake>,
    client: Option<Client>,
    revision: Arc<AtomicU64>,
    commits: Arc<Commits>,
    commit_positions: Positions,
    subscriber: Subscriber,
}

impl Uia {
    fn new(wake: Arc<fifo::Wake>) -> Self {
        Self {
            client: None, revision: Arc::new(AtomicU64::new(1)),
            commits: Arc::new(Commits::with_wake(Some(wake.clone()))), wake,
            commit_positions: Positions::default(), subscriber: Subscriber::default(),
        }
    }
}

/// The commit subscription of the UIA worker.
#[derive(Default)]
struct Subscriber {
    /// The focus generation whose commits the client may deliver; zero for
    /// none.
    desired: Arc<AtomicU64>,
    current: Option<Subscription>,
    /// The editable focus element of the latest completed focus read, and
    /// its automation revision.
    editable: Option<(VisitBinding, FocusAtReceipt, u64)>,
}

/// The focus read whose editable element delivers commits.
#[derive(Clone)]
struct Subscription {
    bound: super::grant::BoundFocus,
    read: ReadBinding,
    focus: FocusAtReceipt,
    /// The automation revision of the read.
    revision: u64,
}

impl Subscriber {
    /// Subscribes to the commits of the editable element a focus read
    /// returned.
    fn arm_commits(&mut self, subscription: Subscription, completed: Option<QpcTick>) {
        let Subscription { read, focus, revision, .. } = subscription;
        self.editable = completed.map(|_| (read.visit, focus, revision));
        self.desired.store(read.visit.focus_generation.0, Release);
        self.current = Some(subscription);
    }

    /// Ends the subscription; no commit is desired any more.
    fn drop_subscription(&mut self) {
        self.desired.store(0, Release);
        self.current = None;
        self.editable = None;
    }
}

/// The outcome of a UIA read, and whether it found an editable element of a
/// focus that is not password style. `stale` rechecks the read's scope.
fn uia_outcome(
    result: uia::Read, read: ReadBinding, window: WindowProcess, focus: Option<FocusSnapshot>,
    stale: impl Fn() -> bool,
) -> Result<(ReadOutcome<UiaEvidence>, bool)> {
    let (dpi, dpi_awareness) = if !stale() && result.element.is_some() {
        window_dpi(window)
    } else { (None, None) };
    let mut editable = false;
    let outcome = if result.completed.is_none_or(|end| end >= read.deadline_qpc) {
        ReadOutcome::Unavailable(ReadUnavailable::TimedOut)
    } else if stale() {
        ReadOutcome::Unavailable(ReadUnavailable::Stale)
    } else if let Some(element) = result.element {
        editable = result.target == TextClassification::Editable
            && focus.is_some_and(|focus| focus.focus.password_style == Some(false));
        ReadOutcome::Observed(UiaEvidence { target: result.target, dpi, dpi_awareness,
            element: element.try_into().map_err(|_| Failure::Protocol)? })
    } else {
        // A completed read without an element is reported as unavailable.
        ReadOutcome::Unavailable(result.status.err().unwrap_or(ReadUnavailable::Unavailable))
    };
    Ok((outcome, editable))
}

fn unavailable<T>(read: ReadBinding, now: QpcTick, status: ReadUnavailable) -> ReadEvidence<T> {
    ReadEvidence { binding: read, started_qpc: None, completed_qpc: Some(now), outcome: ReadOutcome::Unavailable(status) }
}

fn observed<T>(read: ReadBinding, start: QpcTick, value: Option<T>) -> Result<ReadEvidence<T>> {
    let end = qpc()?;
    let outcome = if end >= read.deadline_qpc {
        ReadOutcome::Unavailable(ReadUnavailable::TimedOut)
    } else {
        value.map_or(ReadOutcome::Unavailable(ReadUnavailable::Unavailable), ReadOutcome::Observed)
    };
    Ok(ReadEvidence { binding: read, started_qpc: Some(start), completed_qpc: Some(end), outcome })
}

#[cfg(test)]
mod seen_window_tests {
    use super::*;
    use screen_fix_protocol::{WindowId, ipc::ProcessInstance};
    use std::num::NonZeroU32;

    #[test]
    fn delivery_rechecks_time_and_cancellation_after_target_resolution() {
        let state = AtomicState::new(ReadState::HandedOff);
        let deadline = QpcTick(100);
        assert!(delivery_status(state.load(), QpcTick(99), deadline).is_none());
        assert!(matches!(delivery_status(state.load(), deadline, deadline), Some(ReadUnavailable::TimedOut)));
        cancel_read(&state);
        assert!(matches!(delivery_status(state.load(), QpcTick(99), deadline), Some(ReadUnavailable::Stale)));
        assert!(matches!(delivery_status(state.load(), deadline, deadline), Some(ReadUnavailable::Stale)));
    }

    #[test]
    fn cancelled_read_cannot_transfer_or_retire_its_delivery_early() {
        use ReadState::*;
        let state = AtomicState::new(Running);
        cancel_read(&state);
        assert!(state.load() == Cancelled);
        assert!(!state.transition(Running, HandedOff));
        assert!(state.transition(Cancelled, TimedOut));
        assert!(state.transition(TimedOut, Returned));
        let state = AtomicState::new(HandedOff);
        assert!(!state.transition(Running, Cancelled));
        cancel_read(&state);
        assert!(state.load() == CancelledDelivery);
        assert!(!state.transition(Cancelled, Returned));
        assert!(!state.transition(Cancelled, TimedOut));
        assert!(state.transition(CancelledDelivery, CancelledReturn));
        let fast = AtomicState::new(Returned);
        cancel_read(&fast);
        assert!(fast.load() == CancelledReturn);
    }

    #[test]
    fn context_replaces_reused_handles_and_keeps_only_surviving_updates() {
        let (send, mut updates) = fifo::channel_with_capacity(Default::default(), MAX_SEEN_WINDOWS);
        let mut seen = SeenWindows::default();
        let original = WindowProcess {
            window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 },
        };
        send.send(original);
        seen.receive(&mut updates);
        let mut replacement = original;
        replacement.process.creation_filetime = 2;
        send.send(replacement);
        send.send(replacement);
        seen.receive(&mut updates);
        assert_eq!(seen.0.len(), 1);
        assert!(seen.find(original.into()).is_none());
        assert!(seen.find(replacement.into()) == Some(replacement));
        for id in 2..=MAX_SEEN_WINDOWS as u64 + 2 {
            send.send(WindowProcess { window: WindowId(id), ..original });
        }
        drop(send);
        seen.receive(&mut updates);
        assert_eq!(seen.0.len(), MAX_SEEN_WINDOWS);
        assert_eq!(seen.0.front().unwrap().window, WindowId(3));
        assert!(seen.find(replacement.into()).is_none());
    }
}
