use std::{
    cell::Cell,
    collections::VecDeque,
    num::NonZeroU64,
    sync::{Arc, mpsc, atomic::{AtomicUsize, Ordering}},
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
const CONTROL_QUEUE: usize = 8;
const QUERY_QUEUE: usize = 8;
/// Query slots an optional read never takes, so that a required held read
/// and the cancel of its predecessor always find room (D2).
const REQUIRED_QUERY_SLOTS: usize = 2;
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
    /// Queries admitted and not yet selected for pipe I/O.
    queued_queries: Arc<AtomicUsize>,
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
        let _ = self.failure.try_send(failure);
        self.cancel.cancel();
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
        let (commands, command_queue) = channel::channel::<Commands>(Default::default());
        let (queries, query_queue) = channel::channel::<(ContextCommand, Instant)>(Default::default());
        let queued_queries = Arc::new(AtomicUsize::new(0));
        let taken_queries = Arc::clone(&queued_queries);
        let result = (|| {
            let status = read_batch(&connection, status, "elevated-control-read", channel::CAPACITY, Some(until),
                |record| record.ok_or(Failure::Protocol))?;
            // An undecodable input record is counted, not transport-fatal (§6.2).
            let input = read_batch(&connection, input, "elevated-input-read", EVIDENCE_SLOTS, None, Ok)?;
            // Malformed context is a protocol error. Decoded observations may be evicted.
            let observation = read_batch(&connection, observation, "elevated-context-read", channel::CAPACITY, None,
                |record| Ok((clock::qpc().map_err(|_| Failure::Supervisor)?, record.ok_or(Failure::Protocol)?)))?;
            spawn(&connection, "elevated-control-write", move || {
                command.send(&Control::Configure { approved_count, pen_hid }, until)?;
                for key in keys {
                    command.send(&Control::Approval(key), until)?;
                }
                command.send(&Control::SealConfiguration, until)?;
                write_batches(command_queue, CONTROL_QUEUE, |batch| {
                    command.send(&batch.first, batch.until)?;
                    if let Some(next) = batch.then {
                        command.send(&next, batch.until)?;
                    }
                    Ok(())
                })
            })?;
            spawn(&connection, "elevated-context-write", move || {
                write_batches(query_queue, QUERY_QUEUE, |(request, until)| {
                    taken_queries.fetch_sub(1, Ordering::AcqRel);
                    query.send(&request, until)
                })
            })?;
            Ok(Self { connection, failures, command: commands, query: queries, queued_queries, status, input, observation })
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
        match self.command.send_counted(batch, |_| ()) {
            channel::Delivery::Queued | channel::Delivery::Evicted(()) => Ok(()),
            channel::Delivery::Closed => Err(Failure::Transport),
        }
    }

    /// Queue a required query; a full queue fails the connection.
    pub(super) fn query(&self, request: ContextCommand) -> Result<()> {
        self.failures.check(&self.connection.cancel)?;
        if self.send_query(request, QUERY_QUEUE)? { Ok(()) } else { Err(Failure::Transport) }
    }

    /// Keep the two existing required-query positions free for required work.
    pub(super) fn try_query(&self, request: ContextCommand) -> Result<bool> {
        self.failures.check(&self.connection.cancel)?;
        self.send_query(request, QUERY_QUEUE - REQUIRED_QUERY_SLOTS)
    }

    fn send_query(&self, request: ContextCommand, limit: usize) -> Result<bool> {
        if self.queued_queries.try_update(Ordering::AcqRel, Ordering::Acquire,
            |queued| (queued < limit).then_some(queued + 1)).is_err()
        {
            return Ok(false);
        }
        let deadline = Instant::now() + WRITE_BUDGET;
        match self.query.send_counted((request, deadline), |_| ()) {
            channel::Delivery::Queued => Ok(true),
            channel::Delivery::Evicted(()) => {
                self.queued_queries.fetch_sub(1, Ordering::AcqRel);
                Ok(true)
            }
            channel::Delivery::Closed => {
                self.queued_queries.fetch_sub(1, Ordering::AcqRel);
                Err(Failure::Transport)
            }
        }
    }

    pub(super) fn admit_incoming(&mut self) {
        // Intake also runs while a visit is waiting to open. Keep the latest
        // full batch until the selector is allowed to dispatch it.
        self.input.admit_latest(EVIDENCE_SLOTS);
        self.status.admit();
        self.observation.admit_latest(channel::CAPACITY);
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
        self.status.report("status");
        self.input.report("input");
        self.observation.report("context");
    }
}

fn spawn(
    connection: &Arc<Connection>,
    name: &'static str,
    work: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    let connection = Arc::clone(connection);
    thread::Builder::new().name(name.into()).spawn(crate::devlog::inherit(move || {
        if let Err(failure) = work() {
            connection.record(failure);
        }
    })).map(|_| ()).map_err(|_| Failure::Supervisor)
}

/// The native writer drains its FIFO before each pipe write. The command
/// pair in a renewal/transition remains one operation through admission.
fn write_batches<T>(mut incoming: channel::Receiver<T>, limit: usize,
    mut write: impl FnMut(T) -> Result<()>) -> Result<()> {
    incoming.bind();
    // One operation for this pass plus the existing waiting allowance.
    // Query admission already bounds all outstanding queries to QUERY_QUEUE.
    let capacity = limit + 1;
    let mut pending = VecDeque::with_capacity(capacity);
    let mut displaced = 0_u64;
    loop {
        for _ in 0..channel::CAPACITY {
            let Ok(batch) = incoming.try_recv() else { break; };
            if pending.len() == capacity {
                pending.pop_front();
                displaced = displaced.saturating_add(1);
            }
            pending.push_back(batch);
        }
        if let Some(batch) = pending.pop_front() {
            write(batch)?;
        } else if incoming.is_drained() {
            crate::devlog::devlog!("elevated", "pipe writer transport={:?} local_evictions={displaced}", incoming.counts());
            return Ok(());
        } else {
            incoming.wait(None);
        }
    }
}

#[test]
fn full_control_batch_discards_whole_oldest_pair_and_drains_after_close() {
    let (send, incoming) = channel::channel(Default::default());
    for id in 0..channel::CAPACITY {
        send.send((id, Some(id)));
    }
    drop(send);
    let mut written = Vec::new();
    let result = write_batches(incoming, CONTROL_QUEUE, |pair| {
        written.push(pair);
        Ok(())
    });
    assert!(result.is_ok());
    let first = channel::CAPACITY - (CONTROL_QUEUE + 1);
    assert_eq!(written, (first..channel::CAPACITY).map(|id| (id, Some(id))).collect::<Vec<_>>());
}

/// Local records admitted before the selector processes the lane.
struct ReadBatch<T> {
    incoming: channel::Receiver<T>,
    pending: VecDeque<T>,
    displaced: u64,
}

impl<T> ReadBatch<T> {
    fn report(&self, lane: &str) {
        crate::devlog::devlog!("elevated", "reader={lane} transport={:?} pending={} local_evictions={}",
            self.incoming.counts(), self.pending.len(), self.displaced);
    }

    fn admit(&mut self) {
        while self.pending.len() < channel::CAPACITY {
            let Ok(item) = self.incoming.try_recv() else { break; };
            self.pending.push_back(item);
        }
    }

    fn admit_latest(&mut self, limit: usize) {
        for _ in 0..limit {
            let Ok(item) = self.incoming.try_recv() else { break; };
            if self.pending.len() == limit {
                self.pending.pop_front();
                self.displaced = self.displaced.saturating_add(1);
            }
            self.pending.push_back(item);
        }
    }

    fn next(&mut self, failures: &Failures, cancel: &Cancellation) -> Result<Option<T>> {
        if let Some(item) = self.pending.pop_front() { return Ok(Some(item)); }
        // A producer can publish its terminal record between this poll's
        // intake and close. Admit that tail on the next service boundary.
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
            let item = match source.receive_lossy(deadline).and_then(&received) {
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
    Ok(ReadBatch { incoming, pending: VecDeque::new(), displaced: 0 })
}

#[test]
fn closed_read_batch_distinguishes_transport_and_local_evictions() {
    let (send, incoming) = channel::channel_with_capacity(Default::default(), 3);
    let mut batch = ReadBatch { incoming, pending: VecDeque::new(), displaced: 0 };
    for id in 0..4 { send.send(id); }
    batch.admit_latest(3);
    assert_eq!(batch.pending.pop_front(), Some(1));
    for id in 4..7 { send.send(id); }
    drop(send);
    batch.admit_latest(3);
    assert!(batch.incoming.is_drained());
    assert_eq!(batch.incoming.counts().evicted, 1);
    assert_eq!(batch.displaced, 2);
    assert_eq!(batch.pending.into_iter().collect::<Vec<_>>(), [4, 5, 6]);
}
