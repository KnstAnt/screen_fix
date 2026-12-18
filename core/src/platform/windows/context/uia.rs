//! Windows UI Automation calls and COM lifetimes belong to this windowless
//! MTA owner. An unresponsive provider cannot block the context or input gate.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::{Acquire, Release}},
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
use super::super::{ProbeError, io_error, pipeline::channel};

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


}

pub(in crate::platform::windows) struct FocusGuard {
    generation: FocusGeneration,
    expected_revision: u64,
    desired: Arc<AtomicU64>,
    revision: Arc<AtomicU64>,
}

impl FocusGuard {
    #[cfg(test)]
    pub fn fixture(generation: FocusGeneration) -> Self {
        let gate = Gate::default();
        gate.desired.store(generation.0, Release);
        Self { generation, expected_revision: 0, desired: gate.desired, revision: gate.revision }
    }

    pub fn current(&self) -> bool {
        self.desired.load(Acquire) == self.generation.0
            && self.revision.load(Acquire) == self.expected_revision
    }
}

#[derive(Default)]
struct Gate {
    wake: Arc<channel::Wake>,
    desired: Arc<AtomicU64>,
    revision: Arc<AtomicU64>,
}

impl Gate {
    fn invalid(&self, request: NativeRequest) -> Option<ReadUnavailable> {
        let desired = self.desired.load(Acquire);
        if desired == 0 || (matches!(request.query, NativeQuery::Focus { .. })
            && (request.generation.0 != desired || request.focus_revision != self.revision.load(Acquire)))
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
    commits: Arc<CommitQueue>,
}

#[cfg(feature = "dev-log")]
fn classify(requests: &channel::Sender<Request>) {
    requests.classify(&["Focus", "Pointer"], |request| match request.query { Query::Focus(_) => 0, Query::Pointer { .. } => 1 });
}

impl Worker {
    pub fn start(scrubber: MetadataScrubber) -> Result<Self, ProbeError> {
        let gate = Arc::new(Gate::default());
        let (requests, mut queued) = channel::channel::<Request>(gate.wake.clone());
        #[cfg(feature = "dev-log")]
        classify(&requests);
        let (completed, results) = channel::channel(Default::default());
        let commits = Arc::new(CommitQueue::new());
        let worker_commits = Arc::clone(&commits);
        let worker_gate = Arc::clone(&gate);
        thread::Builder::new().name("context-uia-mta".into()).spawn(crate::devlog::inherit(move || {
            let Ok(mut client) = Client::open(Arc::clone(&worker_gate.revision), worker_gate.wake.clone()) else {
                // Closing results also resolves outstanding requests in Queries.
                return;
            };
            let invalid = |request| worker_gate.invalid(request);
            queued.bind();
            loop {
                let next = queued.try_recv().ok();
                if next.is_none() {
                    if queued.is_closed() && queued.is_empty() { break; }
                    queued.wait(None);
                    if !queued.is_empty() || queued.is_closed() { continue; }
                }
                client.remove_stale_subscription(&invalid);
                let Some(request) = next else { continue; };
                let native = request.native();
                if invalid(native).is_some() {
                    continue;
                }
                let read = Read::observed(request, client.read(native, &scrubber, &invalid));
                let returned = !matches!(completed.send_counted(read, |_| ()), channel::Delivery::Closed);
                client.finish_read(returned, &invalid, &worker_gate.desired, &worker_gate.revision, &worker_commits);
            }
            #[cfg(feature = "dev-log")]
            crate::devlog::batch(|batch| {
                for op in queued.operation_counts() { crate::devlog::devlog!(batch; "fifo", "uia_request={op:?}"); }
            });
        })).map_err(|error| io_error("Start the UI Automation MTA worker", error))?;
        Ok(Self { requests, results, gate, commits })
    }

    pub fn retain_generation(&self, generation: FocusGeneration) {
        if self.gate.desired.swap(generation.0, std::sync::atomic::Ordering::AcqRel) != generation.0 {
            self.gate.wake.publish();
        }
    }

    pub fn focus_revision(&self) -> u64 {
        self.gate.revision.load(Acquire)
    }

    pub fn submit(&self, request: Request) -> bool {
        !matches!(self.requests.send_counted(request, |_| ()), channel::Delivery::Closed)
    }

    pub fn try_result(&mut self) -> Option<Read> {
        self.results.try_recv().ok()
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
        !self.results.is_closed()
    }

    pub fn failure(&self) -> Option<&'static str> {
        self.results.is_closed().then_some("UI Automation worker")
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.gate.desired.store(0, Release);
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("fifo", "uia_requests={:?} uia_results={:?} uia_commits={:?}", self.requests.counts(), self.results.counts(), self.commits.counts());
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
    #[cfg(feature = "dev-log")]
    classify(&requests);
    let gate = Gate::default();
    let expires = Instant::now() + DEADLINE;
    for id in 1..=channel::CAPACITY as u64 + 1 {
        let visit = super::tests::visit(id, 1, 1, 1);
        gate.desired.store(id, Release);
        requests.send(Request { id: RequestId(id), generation: visit.generation, focus_revision: 0,
            requested: QpcTick(1), expires, query: Query::Focus(visit) });
    }
    #[cfg(feature = "dev-log")]
    {
        let counts = queued.counts();
        let focus = queued.operation_counts()[0];
        println!("PERF_FIFO uia capacity={} initial={} depth={} peak={} operation={} attempts={} accepted={} received={} replaced={} merged={} closed={} replaced_max_us={:?}",
            counts.capacity, counts.traffic.initial_depth, counts.depth, counts.observed_peak, focus.kind, focus.attempts,
            focus.traffic.accepted, focus.received, focus.traffic.replaced, focus.traffic.merged, focus.traffic.rejected_closed,
            focus.traffic.replaced_max_us);
        assert_eq!(focus.traffic.replaced, 1);
    }
    assert_eq!(queued.depth(), channel::CAPACITY);
    #[cfg(feature = "dev-log")]
    assert_eq!(queued.counts().evicted, 1);
    let mut eligible = Vec::new();
    while let Ok(request) = queued.try_recv() {
        let native = request.native();
        assert_eq!(native.expires, expires);
        if gate.invalid(native).is_none() {
            gate.revision.store(native.focus_revision + 1, Release);
            assert!(gate.invalid(native).is_some());
            eligible.push(request.id);
        }
    }
    assert_eq!(eligible, [RequestId(channel::CAPACITY as u64 + 1)]);
}

#[cfg(test)]
impl Worker {
    // No COM or desktop. The fixture drives the same two FIFO endpoints by hand.
    pub(super) fn synthetic_pair() -> (Self, channel::Receiver<Request>, channel::Sender<Read>) {
        let gate = Arc::new(Gate::default());
        let (requests, queued) = channel::channel(gate.wake.clone());
        #[cfg(feature = "dev-log")]
        classify(&requests);
        let (completed, results) = channel::channel(Default::default());
        (Self { requests, results, gate, commits: Arc::new(CommitQueue::new()) }, queued, completed)
    }

    pub(super) fn synthetic_current(&self, request: Request) -> bool {
        self.gate.invalid(request.native()).is_none()
    }
}
