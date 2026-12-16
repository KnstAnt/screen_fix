//! One bounded native IME reader. Synchronous window messages run only here.

use std::{thread, time::{Duration, Instant}};

use screen_fix_native_observation::ime::{has_ime, read};

pub(in crate::platform::windows) use screen_fix_native_observation::ime::State;

use crate::protocol::{FocusGeneration, RequestId};

use super::Visit;
use super::super::{ProbeError, io_error, pipeline::channel};

const BUDGET: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Focus(FocusGeneration),
    Key(RequestId),
}

#[derive(Clone, Copy)]
struct Request {
    kind: Kind,
    visit: Visit,
    expires: Instant,
}

struct Outcome {
    kind: Kind,
    state: State,
}

pub(super) struct Reader {
    requests: channel::Sender<Request>,
    results: channel::Receiver<Outcome>,
    pending_focus: Option<Request>,
    pending_key: Option<Request>,
    focus_result: Option<(FocusGeneration, State)>,
    key_result: Option<(RequestId, State)>,
}

#[cfg(feature = "dev-log")]
fn classify(requests: &channel::Sender<Request>) {
    requests.classify(&["Focus", "Key"], |request| match request.kind { Kind::Focus(_) => 0, Kind::Key(_) => 1 });
}

impl Reader {
    pub fn spawn() -> Result<Self, ProbeError> {
        let (requests, mut queued) = channel::channel::<Request>(Default::default());
        #[cfg(feature = "dev-log")]
        classify(&requests);
        let (returned, results) = channel::channel(Default::default());
        thread::Builder::new().name("context-ime".into()).spawn(crate::devlog::inherit(move || {
            queued.bind();
            while !queued.is_closed() {
                let Ok(request) = queued.try_recv() else {
                    if queued.is_closed() { break; }
                    queued.wait(None);
                    continue;
                };
                // Reader owns both the request sender and the only result receiver.
                let state = read(request.visit.foreground, request.visit.native, request.expires, || !queued.is_closed());
                returned.send(Outcome { kind: request.kind, state });
            }
            #[cfg(feature = "dev-log")]
            crate::devlog::batch(|batch| {
                crate::devlog::devlog!(batch; "fifo", "ime_requests={:?} ime_results={:?}", queued.counts(), returned.counts());
                for op in queued.operation_counts() { crate::devlog::devlog!(batch; "fifo", "ime_request={op:?}"); }
            });
        })).map_err(|error| io_error("Start the IME context reader", error))?;
        Ok(Self { requests, results, pending_focus: None, pending_key: None, focus_result: None, key_result: None })
    }

    fn submit(&mut self, request: Request) -> bool {
        self.requests.send_or_return(request, |_| ()).is_ok()
    }

    fn complete(&mut self, result: Outcome) {
        match result.kind {
            Kind::Focus(generation) if self.pending_focus.is_some_and(|pending| pending.kind == result.kind) => {
                self.pending_focus = None;
                self.focus_result = Some((generation, result.state));
            }
            Kind::Key(id) if self.pending_key.is_some_and(|pending| pending.kind == result.kind) => {
                self.pending_key = None;
                self.key_result = Some((id, result.state));
            }
            _ => {}
        }
    }

    pub fn focus_changed(&mut self, visit: Option<Visit>) {
        self.pending_focus = None;
        self.pending_key = None;
        self.focus_result = None;
        self.key_result = None;
        let Some(visit) = visit else { return };
        match has_ime(visit.native) {
            Some(false) => self.focus_result = Some((visit.generation, State::NotIme)),
            None => self.focus_result = Some((visit.generation, State::Unknown)),
            Some(true) => {
                let request = Request { kind: Kind::Focus(visit.generation), visit, expires: Instant::now() + BUDGET };
                if self.submit(request) {
                    self.pending_focus = Some(request);
                } else {
                    self.focus_result = Some((visit.generation, State::Unknown));
                }
            }
        }
    }

    pub fn poll(&mut self) {
        let now = Instant::now();
        for _ in 0..channel::CAPACITY {
            let Ok(result) = self.results.try_recv() else { break; };
            self.complete(result);
        }
        if let Some(pending) = self.pending_focus && now >= pending.expires {
            self.pending_focus = None;
            self.focus_result = Some((pending.visit.generation, State::Unknown));
        }
        if let Some(pending) = self.pending_key && now >= pending.expires && let Kind::Key(id) = pending.kind {
            self.pending_key = None;
            self.key_result = Some((id, State::Unknown));
        }
    }

    pub fn focus_state(&self, generation: FocusGeneration) -> Option<State> {
        self.focus_result.filter(|(owner, _)| *owner == generation).map(|(_, state)| state)
    }

    pub fn key_state(&mut self, visit: Visit, key: RequestId, remaining: Duration) -> Option<State> {
        self.poll();
        match has_ime(visit.native) {
            Some(false) => return Some(State::NotIme),
            None => return Some(State::Unknown),
            Some(true) => {}
        }
        if let Some((id, state)) = self.key_result.take() && id == key {
            return Some(state);
        }
        if self.pending_key.is_some_and(|request| request.kind == Kind::Key(key)) {
            return None;
        }
        let request = Request { kind: Kind::Key(key), visit, expires: Instant::now() + BUDGET.min(remaining) };
        if !self.submit(request) {
            return Some(State::Unknown);
        }
        self.pending_key = Some(request);
        None
    }
}

#[test]
fn queued_focus_changes_keep_the_latest_request_and_ignore_old_replies() {
    let (requests, mut queued) = channel::channel(Default::default());
    #[cfg(feature = "dev-log")]
    classify(&requests);
    let (_returned, results) = channel::channel(Default::default());
    let mut reader = Reader { requests, results, pending_focus: None, pending_key: None, focus_result: None, key_result: None };
    let expires = Instant::now() + BUDGET;
    for generation in 1..=channel::CAPACITY as u64 + 1 {
        let visit = super::tests::visit(generation, 1, 1, 1);
        let request = Request { kind: Kind::Focus(visit.generation), visit, expires };
        assert!(reader.submit(request));
        reader.pending_focus = Some(request);
    }
    #[cfg(feature = "dev-log")]
    {
        let counts = queued.counts();
        let focus = queued.operation_counts()[0];
        println!("PERF_FIFO ime capacity={} initial={} depth={} peak={} operation={} attempts={} accepted={} received={} replaced={} merged={} closed={} replaced_max_us={:?}",
            counts.capacity, counts.traffic.initial_depth, counts.depth, counts.observed_peak, focus.kind, focus.attempts,
            focus.traffic.accepted, focus.received, focus.traffic.replaced, focus.traffic.merged, focus.traffic.rejected_closed,
            focus.traffic.replaced_max_us);
        assert_eq!(focus.traffic.replaced, 1);
    }
    assert_eq!(queued.depth(), channel::CAPACITY);
    #[cfg(feature = "dev-log")]
    assert_eq!(queued.counts().evicted, 1);
    let latest = FocusGeneration(channel::CAPACITY as u64 + 1);
    let mut handled = Vec::new();
    while let Ok(request) = queued.try_recv() {
        handled.push(request.visit.generation.0);
        assert_eq!(request.expires, expires);
        assert!(reader.focus_state(latest).is_none());
        reader.complete(Outcome { kind: request.kind, state: State::Closed });
    }
    assert!(handled.into_iter().eq(2..=latest.0));
    assert_eq!(reader.focus_state(latest), Some(State::Closed));
}
