//! Windows UI Automation calls and COM lifetimes belong to this windowless
//! MTA owner. An unresponsive provider cannot block the context or input gate.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::{Acquire, Release}},
    },
    thread,
    time::{Duration, Instant},
};

use screen_fix_native_observation::{
    uia::{Client, Query as NativeQuery, Read as NativeRead, Request as NativeRequest, TextClassification},
    uia_commits::{Commit, Queue as CommitQueue},
};

pub(super) use screen_fix_native_observation::uia::{Element, ReadUnavailable, window_at, window_root};

use crate::{
    capture::context::TextTarget,
    protocol::{FocusGeneration, GeometryId, PhysicalPoint, QpcTick, RequestId, ipc::ProcessInstance},
};

use super::{Visit, identity::{MetadataScrubber, WindowProcess}};
use super::super::{ProbeError, clock, io_error, pipeline::channel};

const QUEUE: usize = 8;
pub(super) const DEADLINE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
pub(super) enum Query {
    Focus(Visit),
    Pointer { point: PhysicalPoint, window: WindowProcess, root: WindowProcess, geometry: GeometryId, action_at: Option<QpcTick> },
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub id: RequestId,
    pub generation: FocusGeneration,
    pub focus_revision: u64,
    pub requested: QpcTick,
    pub expires: Instant,
    pub query: Query,
}

pub(super) struct Read {
    pub request: Request,
    pub started: Option<QpcTick>,
    pub completed: Option<QpcTick>,
    pub status: Result<(), ReadUnavailable>,
    pub target: TextTarget,
    pub element: Option<Element>,
    pub scoped_dpi: Option<(Option<std::num::NonZeroU32>, Option<i32>)>,
}

impl Read {
    fn observed(request: Request, native: NativeRead) -> Self {
        let target = match native.target {
            TextClassification::Password => TextTarget::Password,
            TextClassification::Editable => TextTarget::Editable,
            TextClassification::NonText => TextTarget::NonText,
            TextClassification::PossiblySensitive => TextTarget::PossiblySensitive,
            TextClassification::TypingUnknown => TextTarget::TypingUnknown,
        };
        Self { request, started: native.started, completed: native.completed,
            status: native.status, target, element: native.element, scoped_dpi: None }
    }

    /// A read that ended with `status` and no evidence; its target stays possibly sensitive.
    pub(super) fn unavailable(request: Request, completed: Option<QpcTick>, status: ReadUnavailable) -> Self {
        Self { request, started: None, completed, status: Err(status), target: TextTarget::PossiblySensitive, element: None, scoped_dpi: None }
    }

    fn outcome(request: Request, started: Option<QpcTick>, reason: ReadUnavailable) -> Self {
        Self { started, ..Self::unavailable(request, clock::qpc().ok(), reason) }
    }
}

pub(in crate::platform::windows) struct FocusGuard {
    generation: FocusGeneration,
    expected_revision: u64,
    desired: Arc<AtomicU64>,
    revision: Arc<AtomicU64>,
}

impl FocusGuard {
    pub fn current(&self) -> bool {
        self.desired.load(Acquire) == self.generation.0
            && self.revision.load(Acquire) == self.expected_revision
    }
}

#[derive(Default)]
struct Gate {
    desired: Arc<AtomicU64>,
    revision: Arc<AtomicU64>,
    pointer_id: AtomicU64,
    /// The client failed to open; every request resolves as unavailable.
    unopened: AtomicBool,

}

impl Gate {
    fn invalid(&self, request: NativeRequest) -> Option<ReadUnavailable> {
        if request.generation.0 != self.desired.load(Acquire)
            || request.focus_revision != self.revision.load(Acquire)
            || (matches!(request.query, NativeQuery::Pointer { .. }) && request.id.0 != self.pointer_id.load(Acquire))
        {
            Some(ReadUnavailable::Stale)
        } else {
            None
        }
    }
}

pub(super) struct Worker {
    requests: channel::Sender<Request>,
    results: channel::Receiver<Read>,
    gate: Arc<Gate>,
    thread: thread::JoinHandle<()>,
    commits: Arc<CommitQueue>,
}

impl Worker {
    pub fn start(scrubber: MetadataScrubber) -> Result<Self, ProbeError> {
        let (requests, mut queued) = channel::channel::<Request>(Default::default());
        let (completed, results) = channel::channel(Default::default());
        let gate = Arc::new(Gate::default());
        let commits = Arc::new(CommitQueue::new());
        let worker_commits = Arc::clone(&commits);
        let worker_gate = Arc::clone(&gate);
        let thread = thread::Builder::new().name("context-uia-mta".into()).spawn(crate::devlog::inherit(move || {
            let mut client = Client::open(Arc::clone(&worker_gate.revision)).ok();
            worker_gate.unopened.store(client.is_none(), Release);
            let invalid = |request| worker_gate.invalid(request);
            queued.bind();
            let mut pending = VecDeque::with_capacity(QUEUE);
            loop {
                let next = super::next_read(&mut queued, &mut pending, QUEUE, |old| {
                    completed.send(Read::outcome(old, None, ReadUnavailable::Unavailable));
                });
                if next.is_none() {
                    if queued.is_closed() && queued.is_empty() { break; }
                    queued.wait(Some(Instant::now() + Duration::from_millis(50)));
                    if !queued.is_empty() || queued.is_closed() { continue; }
                }
                if let Some(client) = &mut client {
                    client.remove_stale_subscription(&invalid);
                }
                let Some(request) = next else { continue; };
                let native = request.native();
                if invalid(native).is_some() {
                    continue;
                }
                let read = if let Some(client) = &mut client {
                    Read::observed(request, client.read(native, &scrubber, &invalid))
                } else {
                    Read::outcome(request, None, ReadUnavailable::Unavailable)
                };
                let returned = !matches!(completed.send_counted(read, |_| ()), channel::Delivery::Closed);
                if let Some(client) = &mut client {
                    client.finish_read(returned, &invalid, &worker_gate.desired, &worker_gate.revision, &worker_commits);
                }
            }
        })).map_err(|error| io_error("Start the UI Automation MTA worker", error))?;
        Ok(Self { requests, results, gate, thread, commits })
    }

    pub fn retain_generation(&self, generation: FocusGeneration) {
        self.gate.desired.store(generation.0, Release);
        self.retain_pointer(None);
    }

    pub fn focus_revision(&self) -> u64 {
        self.gate.revision.load(Acquire)
    }

    pub fn retain_pointer(&self, request: Option<RequestId>) {
        self.gate.pointer_id.store(request.map_or(0, |id| id.0), Release);
    }

    pub fn submit(&self, request: Request) -> bool {
        !matches!(self.requests.send_counted(request, |_| ()), channel::Delivery::Closed)
    }

    pub fn results(&mut self) -> impl Iterator<Item = Read> + '_ {
        std::iter::from_fn(|| self.results.try_recv().ok()).take(channel::CAPACITY)
    }

    pub fn focus_guard(&self, generation: FocusGeneration, expected_revision: u64) -> FocusGuard {
        FocusGuard {
            generation, expected_revision, desired: Arc::clone(&self.gate.desired), revision: Arc::clone(&self.gate.revision),
        }
    }

    pub fn commits(&self) -> Vec<Commit> {
        self.commits.take()
    }

    pub fn commit_losses(&self) -> Vec<screen_fix_native_observation::uia_commits::CommitLoss> {
        self.commits.take_loss()
    }

    pub fn running(&self) -> bool {
        !self.thread.is_finished()
    }

    pub fn failure(&self) -> Option<&'static str> {
        self.gate.unopened.load(Acquire).then_some("UI Automation client open")
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.gate.desired.store(0, Release);
    }
}

impl Query {
    pub fn process(self) -> ProcessInstance {
        match self {
            Self::Focus(visit) => visit.foreground.process,
            Self::Pointer { window, .. } => window.process,
        }
    }
}

impl Request {
    fn native(self) -> NativeRequest {
        let query = match self.query {
            Query::Focus(visit) => NativeQuery::Focus { foreground: visit.foreground, native: visit.native },
            Query::Pointer { point, window, root, .. } => NativeQuery::Pointer { point, window, root },
        };
        NativeRequest { id: self.id, generation: self.generation, focus_revision: self.focus_revision,
            expires: self.expires, query }
    }
}

#[test]
fn stale_focus_burst_leaves_the_current_request_eligible() {
    let (requests, mut queued) = channel::channel(Default::default());
    let gate = Gate::default();
    let expires = Instant::now() + DEADLINE;
    for id in 1..=channel::CAPACITY as u64 + 1 {
        let visit = super::tests::visit(id, 1, 1, 1);
        gate.desired.store(id, Release);
        requests.send(Request { id: RequestId(id), generation: visit.generation, focus_revision: 0,
            requested: QpcTick(1), expires, query: Query::Focus(visit) });
    }
    assert_eq!(queued.counts().evicted, 1);
    let mut eligible = Vec::new();
    let mut pending = VecDeque::new();
    let mut displaced = Vec::new();
    while let Some(request) = super::next_read(&mut queued, &mut pending, QUEUE, |old| displaced.push(old.id)) {
        let native = request.native();
        if gate.invalid(native).is_none() {
            assert_eq!(native.expires, expires);
            eligible.push(request.id);
        }
    }
    assert_eq!(displaced, [RequestId(3)]);
    assert_eq!(eligible, [RequestId(channel::CAPACITY as u64 + 1)]);
}
