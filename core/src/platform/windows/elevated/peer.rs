use std::{
    cell::Cell,
    num::NonZeroU64,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use screen_fix_elevated::{Authenticated, Cancellation, Failure, HEARTBEAT, RecorderLanes, Receiver, Result};
use screen_fix_protocol::{AdmissionEpoch, AttemptId, QpcFrequency, QpcTick, SessionId, ipc::elevated::{
    GrantedInput,
    runtime::{ApprovalKey, ContextCommand, Control, Lease, MAX_APPROVED_EXECUTABLES, Observation, Record, Status},
}};

use crate::config::ResolvedProfile;

use super::super::{clock, pipeline::channel};

/// The lease bound: a command or query write fails the connection only when
/// the collector stopped reading for a whole lease, not on a brief stall (E3).
const WRITE_BUDGET: Duration = Duration::from_secs(1);
const IDLE_READ: Duration = Duration::from_secs(86_400);
/// Progress older than this cannot renew the collector lease.
const LEASE_WINDOW: Duration = Duration::from_secs(1);
use screen_fix_native_observation::channel::EVIDENCE_SLOTS;

#[derive(Clone, Copy)]
pub(super) struct Progress {
    pub(super) now: QpcTick,
    pub(super) controller: QpcTick,
    pub(super) pump: QpcTick,
}

pub(super) struct LeaseState {
    one_second: i64,
    heartbeat: i64,
    last: Option<Lease>,
}

impl LeaseState {
    pub(super) fn new(frequency: QpcFrequency) -> Result<Self> {
        let one_second = frequency.ticks(LEASE_WINDOW).ok_or(Failure::Protocol)?;
        let heartbeat = frequency.ticks(HEARTBEAT).ok_or(Failure::Protocol)?.max(1);
        Ok(Self { one_second, heartbeat, last: None })
    }

    pub(super) fn renew(
        &mut self, peer: &Peer, progress: Progress, epoch: Option<AdmissionEpoch>,
        transition: Option<impl FnOnce(Lease) -> Control>,
    ) -> Result<bool> {
        let oldest = progress.now.0.saturating_sub(self.one_second);
        if progress.controller.0 <= oldest || progress.controller > progress.now
            || progress.pump.0 <= oldest || progress.pump > progress.now
            || self.last.is_some_and(|old| old.controller_qpc.0.min(old.pump_qpc.0) <= oldest)
        {
            return Err(Failure::LeaseExpired);
        }
        if let Some(old) = self.last {
            if progress.controller < old.controller_qpc || progress.pump < old.pump_qpc {
                return Err(Failure::LeaseExpired);
            }
            if progress.controller == old.controller_qpc || progress.pump == old.pump_qpc {
                return Ok(false);
            }
            if transition.is_none() && old.epoch == epoch
                && progress.now.0.saturating_sub(old.controller_qpc.0.max(old.pump_qpc.0)) < self.heartbeat
            {
                return Ok(false);
            }
        }
        let sequence = self.last.map_or(Some(1), |old| old.sequence.get().checked_add(1))
            .and_then(NonZeroU64::new).ok_or(Failure::Protocol)?;
        let lease = Lease { sequence, epoch, controller_qpc: progress.controller, pump_qpc: progress.pump };
        let renewal = Control::Renew(lease);
        if let Some(transition) = transition {
            peer.after_renewal(renewal, transition(lease))?;
        } else {
            peer.send(renewal)?;
        }
        self.last = Some(lease);
        Ok(true)
    }

    pub(super) fn due(&self, progress: Progress, epoch: Option<AdmissionEpoch>) -> bool {
        self.last.is_none_or(|last| last.epoch != epoch
            || progress.now.0.saturating_sub(last.controller_qpc.0.max(last.pump_qpc.0)) >= self.heartbeat)
    }
}

pub(super) struct Peer {
    connection: Arc<Connection>,
    failures: Failures,
    command: channel::Sender<Commands>,
    query: channel::Sender<(ContextCommand, Instant)>,
    status: ReadBatch<Status>,
    /// `None` is an input record whose payload did not decode (E3).
    input: ReadBatch<Option<GrantedInput>>,
    observation: ReadBatch<(QpcTick, Observation)>,
}

struct Commands {
    first: Control,
    then: Option<Control>,
    until: Instant,
}

struct Connection {
    cancel: Arc<Cancellation>,
    failure: mpsc::SyncSender<Failure>,
}

impl Connection {
    fn record(&self, failure: Failure) {
        self.cancel.record_failure(&self.failure, failure);
    }

}

struct Failures {
    incoming: mpsc::Receiver<Failure>,
    first: Cell<Option<Failure>>,
}

impl Failures {
    fn first(&self) -> Option<Failure> {
        self.first.get().or_else(|| {
            let failure = self.incoming.try_recv().ok()?;
            self.first.set(Some(failure));
            Some(failure)
        })
    }

    // The writer can fail between check() and enqueue. Its FIFO is dropped
    // only after the writer has offered that failure to this connection.
    fn submitted(&self, delivery: channel::Delivery<()>) -> Result<()> {
        match delivery {
            channel::Delivery::Queued | channel::Delivery::Evicted(()) => Ok(()),
            channel::Delivery::Closed => Err(self.first().unwrap_or(Failure::Transport)),
        }
    }

    fn check(&self, cancel: &Cancellation) -> Result<()> {
        if let Some(first) = self.first() { return Err(first); }
        cancel.check().map_err(|reason| self.first().unwrap_or(reason))
    }
}

impl Peer {
    pub(super) fn start(
        authenticated: Authenticated,
        attempt: &AttemptId,
        session: &SessionId,
        frequency: QpcFrequency,
        profile: &ResolvedProfile,
        until: Instant,
    ) -> Result<Self> {
        let RecorderLanes { scope, cancel, mut command, status, input, mut query, observation } = authenticated.into_runtime()?;
        if scope.attempt != *attempt || scope.session != *session || scope.qpc_frequency != frequency {
            return Err(Failure::Protocol);
        }
        let approved = profile.approved_identities();
        if approved.is_empty() || approved.len() > MAX_APPROVED_EXECUTABLES {
            return Err(Failure::Protocol);
        }
        let approved_count = approved.len() as u8;
        let pen_hid = profile.pen_hid();
        let keys = approved.iter().map(|entry| ApprovalKey::new(entry.executable()).map_err(|_| Failure::Protocol))
            .collect::<Result<Vec<_>>>()?;
        let (failure, incoming) = mpsc::sync_channel(1);
        let failures = Failures { incoming, first: Cell::new(None) };
        let connection = Arc::new(Connection { cancel: Arc::clone(&cancel), failure });
        let (commands, mut command_queue) = channel::channel::<Commands>(Default::default());
        let (queries, mut query_queue) = channel::channel::<(ContextCommand, Instant)>(Default::default());
        let result = (|| {
            let status = read_batch(&connection, status, "elevated-control-read", channel::CAPACITY, Some(until),
                |record| record.ok_or(Failure::Protocol))?;
            // An undecodable input record is counted, not transport-fatal (§6.2).
            let input = read_batch(&connection, input, "elevated-input-read", EVIDENCE_SLOTS, None, Ok)?;
            // Malformed context is a protocol error. Decoded observations may be evicted.
            let observation = read_batch(&connection, observation, "elevated-context-read", channel::CAPACITY, None,
                |record| Ok((clock::qpc().map_err(|_| Failure::Supervisor)?, record.ok_or(Failure::Protocol)?)))?;
            spawn(&connection, "elevated-control-write", move |first| {
                command.send_recorded(&Control::Configure { approved_count, pen_hid }, until, first)?;
                for key in keys {
                    command.send_recorded(&Control::Approval(key), until, first)?;
                }
                command.send_recorded(&Control::SealConfiguration, until, first)?;
                write_batches(&mut command_queue, |batch| {
                    command.send_recorded(&batch.first, batch.until, first)?;
                    if let Some(next) = batch.then {
                        command.send_recorded(&next, batch.until, first)?;
                    }
                    Ok(())
                })
            })?;
            spawn(&connection, "elevated-context-write", move |first| {
                write_batches(&mut query_queue, |(request, until)| {
                    query.send_recorded(&request, until, first)
                })
            })?;
            Ok(Self { connection, failures, command: commands, query: queries, status, input, observation })
        })();
        if result.is_err() {
            cancel.cancel();
        }
        result
    }

    pub(super) fn send(&self, command: Control) -> Result<()> {
        self.send_commands(command, None)
    }

    /// A transition must reference the renewal immediately preceding it.
    pub(super) fn after_renewal(&self, renewal: Control, command: Control) -> Result<()> {
        self.send_commands(renewal, Some(command))
    }

    fn send_commands(&self, first: Control, then: Option<Control>) -> Result<()> {
        self.failures.check(&self.connection.cancel)?;
        let batch = Commands { first, then, until: Instant::now() + WRITE_BUDGET };
        self.failures.submitted(self.command.send_counted(batch, |_| ()))
    }

    pub(super) fn query(&self, request: ContextCommand) -> Result<()> {
        self.failures.check(&self.connection.cancel)?;
        let deadline = Instant::now() + WRITE_BUDGET;
        self.failures.submitted(self.query.send_counted((request, deadline), |_| ()))
    }

    pub(super) fn status(&mut self) -> Result<Option<Status>> { self.status.next(&self.failures, &self.connection.cancel) }

    /// No lane failed and the connection was not cancelled.
    pub(super) fn live(&self) -> bool { self.failures.check(&self.connection.cancel).is_ok() }

    pub(super) fn input(&mut self) -> Result<Option<Option<GrantedInput>>> {
        self.input.next(&self.failures, &self.connection.cancel)
    }

    pub(super) fn observation(&mut self) -> Result<Option<(QpcTick, Observation)>> {
        self.observation.next(&self.failures, &self.connection.cancel)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.connection.cancel.cancel();
        #[cfg(feature = "dev-log")]
        {
            self.status.report("status");
            self.input.report("input");
            self.observation.report("context");
        }
    }
}

fn spawn(
    connection: &Arc<Connection>,
    name: &'static str,
    work: impl FnOnce(&mpsc::SyncSender<Failure>) -> Result<()> + Send + 'static,
) -> Result<()> {
    let connection = Arc::clone(connection);
    thread::Builder::new().name(name.into()).spawn(crate::devlog::inherit(move || {
        // Each failed send_recorded already offered the cause before cancel.
        // Do not publish it again after the owner has freed the first slot.
        let _ = work(&connection.failure);
    })).map(|_| ()).map_err(|_| Failure::Supervisor)
}

/// Keep both commands of a transition in one FIFO entry.
fn write_batches<T>(incoming: &mut channel::Receiver<T>,
    mut write: impl FnMut(T) -> Result<()>) -> Result<()> {
    incoming.bind();
    loop {
        if let Ok(batch) = incoming.try_recv() {
            write(batch)?;
        } else if incoming.is_drained() {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("elevated", "pipe writer transport={:?}", incoming.counts());
            return Ok(());
        } else {
            incoming.wait(None);
        }
    }
}

#[test]
fn control_pairs_drain_in_order_after_close() {
    let (send, mut incoming) = channel::channel(Default::default());
    for id in 0..channel::CAPACITY {
        send.send((id, Some(id)));
    }
    drop(send);
    let mut written = Vec::new();
    let result = write_batches(&mut incoming, |pair| {
        written.push(pair);
        Ok(())
    });
    assert!(result.is_ok());
    assert_eq!(written, (0..channel::CAPACITY).map(|id| (id, Some(id))).collect::<Vec<_>>());
}

struct ReadBatch<T> {
    incoming: channel::Receiver<T>,
}

impl<T> ReadBatch<T> {
    #[cfg(feature = "dev-log")]
    fn report(&self, lane: &str) {
        crate::devlog::devlog!("elevated", "reader={lane} transport={:?}", self.incoming.counts());
    }

    fn next(&mut self, failures: &Failures, cancel: &Cancellation) -> Result<Option<T>> {
        if let Ok(item) = self.incoming.try_recv() { return Ok(Some(item)); }
        let closed = self.incoming.is_closed();
        let live = failures.check(cancel);
        if !self.incoming.is_empty() { return Ok(None); }
        live?;
        if closed { return Err(Failure::Transport); }
        Ok(None)
    }
}

fn read_batch<T: Record + Send + 'static, U: Send + 'static>(
    connection: &Arc<Connection>, mut source: Receiver<T>, name: &'static str, capacity: usize,
    mut first_deadline: Option<Instant>, received: impl Fn(Option<T>) -> Result<U> + Send + 'static,
) -> Result<ReadBatch<U>> {
    let (send, incoming) = channel::channel_with_capacity(Default::default(), capacity);
    let connection = Arc::clone(connection);
    thread::Builder::new().name(name.into()).spawn(crate::devlog::inherit(move || {
        let failure = loop {
            let deadline = first_deadline.take().unwrap_or_else(|| Instant::now() + IDLE_READ);
            let record = match source.receive_lossy(deadline, &connection.failure) {
                Ok(record) => record,
                Err(_) => return, // already offered by the lane, before cancel
            };
            let item = match received(record) {
                Ok(item) => item,
                Err(failure) => break failure,
            };
            if matches!(send.send_counted(item, |_| ()), channel::Delivery::Closed) {
                break Failure::Transport;
            }
        };
        // Publish the cause before last-sender drop makes this FIFO look closed.
        connection.record(failure);
    })).map_err(|_| Failure::Supervisor)?;
    Ok(ReadBatch { incoming })
}

#[test]
fn write_failure_between_check_and_enqueue_survives_another_lane_and_slot_reuse() {
    for (first, other) in [(Failure::Protocol, Failure::PeerExited), (Failure::PeerExited, Failure::Protocol)] {
        let (failure, incoming) = mpsc::sync_channel(1);
        let connection = Connection { cancel: Arc::new(Cancellation::new().unwrap()), failure };
        let failures = Failures { incoming, first: Cell::new(None) };
        let (send, mut receive) = channel::channel(Default::default());
        send.send(1);
        assert!(failures.check(&connection.cancel).is_ok());
        let result = write_batches(&mut receive, |_| {
            connection.cancel.record_failure(&connection.failure, first);
            Err(first)
        });
        assert_eq!(result, Err(first));
        assert_eq!(connection.cancel.check(), Err(Failure::Cancelled));
        connection.record(other);
        drop(receive);
        assert_eq!(failures.submitted(send.send_counted(2, |_| ())), Err(first));
        // A later failure can now enter the empty cell but cannot replace the cached cause.
        assert!(connection.failure.try_send(other).is_ok());
        assert_eq!(failures.check(&connection.cancel), Err(first));
        assert_eq!(failures.submitted(send.send_counted(3, |_| ())), Err(first));
    }
}

#[test]
fn closed_writer_without_a_cause_reports_transport() {
    let (_failure, incoming) = mpsc::sync_channel(1);
    let failures = Failures { incoming, first: Cell::new(None) };
    let (send, receive) = channel::channel(Default::default());
    drop(receive);
    assert_eq!(failures.submitted(send.send_counted(1, |_| ())), Err(Failure::Transport));
}

#[test]
fn read_lane_delivers_the_last_item_before_the_recorded_error() {
    let (failure, incoming) = mpsc::sync_channel(1);
    let connection = Connection { cancel: Arc::new(Cancellation::new().unwrap()), failure };
    let failures = Failures { incoming, first: Cell::new(None) };
    let (send, incoming) = channel::channel(Default::default());
    let mut batch = ReadBatch { incoming };
    send.send(1);
    connection.record(Failure::ReadinessDeadline);
    drop(send);
    assert_eq!(batch.next(&failures, &connection.cancel), Ok(Some(1)));
    assert_eq!(batch.next(&failures, &connection.cancel), Err(Failure::ReadinessDeadline));
}

#[test]
fn closed_read_lane_keeps_the_tail_in_the_transport() {
    let (send, mut incoming) = channel::channel_with_capacity(Default::default(), 3);
    for id in 0..4 { send.send(id); }
    drop(send);
    for id in 1..4 { assert_eq!(incoming.try_recv().unwrap(), id); }
    assert!(incoming.is_drained());
}
