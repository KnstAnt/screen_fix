use std::{
    os::windows::io::BorrowedHandle,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

use screen_fix_native_observation::{
    fifo, held,
    input::{self, Collector, HookForeground, HookScope, RawScope, NativeError, Settings, loss::{Backlog, Sent}},
};
use screen_fix_protocol::{
    QpcFrequency, QpcTick,
    ipc::{
        HelperFailure, HelperFailureStage, HelperToCore, InputRegistration, CollectedInput, ForegroundAtReceipt, Producer,
        elevated::{GrantedInput, HeldSnapshot, InputEvidence, VisitBinding, runtime::CoverageReason},
    },
};

use crate::win::{Failure, Result};

use super::{grant::{BoundFocus, Grant, InputLoss}, witness::HeldAccess};

pub(super) use screen_fix_native_observation::channel::EVIDENCE_SLOTS as SLOTS;

pub(super) struct Item {
    pub(super) focus: BoundFocus,
    pub(super) grant: Arc<Grant>,
    pub(super) record: GrantedInput,
}

pub(super) struct Native {
    pub(super) ready: Receiver<InputRegistration>,
    focus: fifo::Sender<BoundFocus>,
    raw_focus: fifo::Sender<BoundFocus>,
    worker: JoinHandle<std::result::Result<(), NativeError>>,
}

impl Native {
    pub(super) fn start(
        grant: Arc<Grant>, initial: BoundFocus, frequency: QpcFrequency, pen_hid: bool, send: fifo::Sender<Item>, owner_wake: Arc<fifo::Wake>,
    ) -> Result<Self> {
        let (ready, registered) = mpsc::sync_channel(1);
        let (focus, updates) = fifo::channel_with_capacity(Default::default(), 1);
        let (raw_focus, mut raw_updates) = fifo::channel_with_capacity(Default::default(), 1);
        let worker = thread::Builder::new().name("elevated-native-input".into()).spawn(move || {
            let hooks = grant.clone();
            let hook = HookScope { foreground: initial.visit.foreground, open: Box::new(move || hooks.hook_stamp()) };
            let mut raw_bound = initial.clone();
            let serial = grant.clone();
            let raw_grant = grant.clone();
            let raw = RawScope {
                serial: Box::new(move || serial.scope_serial()),
                allowed: Box::new(move |serial| {
                    if let Ok(next) = raw_updates.try_recv() { raw_bound = next; }
                    raw_bound.native.is_some() && raw_bound.abort.check().is_ok()
                        && raw_grant.scope_serial() == serial
                        && raw_grant.read_open_focus(false, raw_bound.native).is_ok()
                        && raw_grant.scope_serial() == serial && raw_bound.abort.check().is_ok()
                }),
            };
            let owner = unsafe { BorrowedHandle::borrow_raw(grant.session().peer.raw()) };
            let wake = unsafe { BorrowedHandle::borrow_raw(grant.stop_event().raw()) };
            let mut output = Output {
                sink: Sink { grant: Arc::clone(&grant), send, focus: initial }, updates, ready, owner_wake, backlog: Backlog::default(),
            };
            input::run_with_scopes(Settings { qpc_frequency: frequency, pen_hid }, owner, wake, &mut output, Some((hook, raw)))
        }).map_err(|_| Failure::Supervisor)?;
        Ok(Self { ready: registered, focus, raw_focus, worker })
    }

    pub(super) fn update_focus(&self, focus: BoundFocus) {
        self.raw_focus.send(focus.clone());
        self.focus.send(focus);
    }

    pub(super) fn ended(&self) -> bool { self.worker.is_finished() }

    pub(super) fn join(self) -> Result<Option<HelperFailure>> {
        let failure = self.worker.join().map_err(|_| Failure::Supervisor)?.err();
        Ok(failure.map(NativeError::into_helper_failure))
    }
}

pub(super) fn held(grant: &Grant, focus: &BoundFocus) -> Result<(QpcTick, QpcTick, Option<HeldSnapshot>)> {
    let start = grant.check_focus(focus.native)?;
    let access = HeldAccess::open(grant.target().window.thread)?;
    let state = held::read();
    if !access.current() { return Err(Failure::TargetAccess); }
    let end = grant.check_focus(focus.native)?;
    if end < start { return Err(Failure::Supervisor); }
    Ok((start, end, state))
}

struct Output {
    sink: Sink,
    updates: fifo::Receiver<BoundFocus>,
    ready: SyncSender<InputRegistration>,
    owner_wake: Arc<fifo::Wake>,
    /// Pending gaps and status records waiting for queue room (E3).
    backlog: Backlog,
}

/// The egress queue of the current binding. It is apart from the backlog,
/// which sends through it.
struct Sink {
    grant: Arc<Grant>,
    send: fifo::Sender<Item>,
    focus: BoundFocus,
}

fn transport() -> NativeError { NativeError::without_code(HelperFailureStage::Transport) }

impl Collector for Output {
    fn stop_requested(&self) -> bool { self.sink.grant.stopped() }
    fn take_environment(&mut self) -> u32 { 0 }

    fn ready(&mut self, registration: InputRegistration) -> std::result::Result<(), NativeError> {
        self.ready.try_send(registration).map_err(|_| transport())?;
        self.owner_wake.publish();
        Ok(())
    }

    fn offer_hook(&mut self, record: HelperToCore, proof: Option<HookForeground>) -> std::result::Result<(), NativeError> {
        self.receive_focus();
        if matches!(&record, HelperToCore::Input(_)) {
            let grant = &self.sink.grant;
            let visit = self.sink.focus.visit;
            let serial = grant.scope_serial();
            let target = visit.foreground;
            match proof {
                Some(p) if p.serial != serial => return Ok(()),
                Some(p) if p.window == target.window && p.pid == target.process.pid.get()
                    && p.thread == target.thread.get() => {}
                _ => {
                    grant.mark_uncertain(&self.sink.focus);
                    return Ok(());
                }
            }
        }
        self.offer_current(record)
    }

    fn offer(&mut self, record: HelperToCore) -> std::result::Result<(), NativeError> {
        self.receive_focus();
        self.offer_current(record)
    }

    fn flush(&mut self) -> std::result::Result<(), NativeError> {
        self.receive_focus();
        if self.backlog.is_empty() { return Ok(()); }
        let sink = &self.sink;
        if sink.grant.read_floor(false).is_err() || sink.focus.abort.check().is_err() { return Ok(()) }
        self.backlog.flush(Producer::ALL, |record| sink.offer(record)).map(drop)
    }

    fn finish(&mut self, _: BorrowedHandle<'_>) -> std::result::Result<(), NativeError> { Ok(()) }
}

impl Output {
    fn receive_focus(&mut self) {
        if let Ok(next) = self.updates.try_recv() {
            if next.visit != self.sink.focus.visit {
                self.backlog.discard_status();
            }
            self.sink.focus = next;
        }
    }

    fn offer_current(&mut self, record: HelperToCore) -> std::result::Result<(), NativeError> {
        let visit = self.sink.focus.visit;
        let floor = self.sink.grant.read_floor(false).ok().filter(|_| self.sink.focus.native.is_some() && self.sink.focus.abort.check().is_ok());
        // A native gap is never dropped: outside the open scope it waits as a
        // pending loss (E3).
        if !floor.is_some_and(|floor| self.eligible(&record, visit, floor)) {
            if matches!(record, HelperToCore::Gap(_)) { self.backlog.drop_record(&record); }
            return Ok(());
        }
        // A status record waits for queue room behind the pending ones; any
        // other record follows its producer's pending gaps.
        let sink = &self.sink;
        self.backlog.offer(record, |record| sink.offer(record))
    }

    fn eligible(&self, record: &HelperToCore, visit: VisitBinding, floor: QpcTick) -> bool {
        let grant = &self.sink.grant;
        match record {
            HelperToCore::Input(input) => {
                let expected = ForegroundAtReceipt {
                    window: visit.foreground.window,
                    process: visit.foreground.process,
                    focus: self.sink.focus.native,
                };
                match scope_decision(input, floor, expected) {
                    ScopeDecision::Accept => true,
                    ScopeDecision::BeforeSnapshot => false,
                    ScopeDecision::Resync => {
                        grant.input_loss(&self.sink.focus, InputLoss {
                            before: input.receipt.qpc,
                            reason: CoverageReason::UncertifiedSource,
                            gap: None,
                        });
                        false
                    }
                }
            }
            HelperToCore::DeviceArrived { receipt, .. } | HelperToCore::DeviceRemoved { receipt, .. } => receipt.qpc > floor,
            HelperToCore::Gap(gap) => gap.first_qpc > floor,
            HelperToCore::Progress(progress) => progress.before_qpc > floor,
            HelperToCore::Environment(state) => state.observed_qpc > floor,
            HelperToCore::OptionalUnavailable { observed_qpc, .. } => *observed_qpc > floor,
            _ => false,
        }
    }
}

impl Sink {
    /// Keep a binding refusal distinct from silent transport eviction.
    fn offer(&self, record: HelperToCore) -> std::result::Result<Sent, NativeError> {
        let evidence = InputEvidence::try_from(record).map_err(|_| transport())?;
        if self.grant.stopped() || self.focus.abort.check().is_err() {
            return Ok(Sent::Full(evidence.into()));
        }
        let record = GrantedInput { visit: self.focus.visit, evidence };
        let item = Item { focus: self.focus.clone(), grant: Arc::clone(&self.grant), record };
        match self.send.send_counted(item, |_| ()) {
            fifo::Delivery::Queued | fifo::Delivery::Evicted(()) => Ok(Sent::Accepted),
            fifo::Delivery::Closed => Err(transport()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ScopeDecision { Accept, BeforeSnapshot, Resync }

fn scope_decision(input: &CollectedInput, floor: QpcTick, expected: ForegroundAtReceipt) -> ScopeDecision {
    // The held snapshot includes the boundary. Buffered Raw records need no tick anchor.
    if input.receipt.qpc <= floor {
        ScopeDecision::BeforeSnapshot
    } else if input.sample.producer().raw_input() && input.foreground_at_receipt != Some(expected) {
        ScopeDecision::Resync
    } else {
        ScopeDecision::Accept
    }
}

#[cfg(test)]
#[path = "motion_resync_tests.rs"]
mod motion_resync_tests;
