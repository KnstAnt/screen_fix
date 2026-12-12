use std::{
    collections::VecDeque, path::Path,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    thread, time::{Duration, Instant},
};

pub(in crate::platform::windows) use screen_fix_native_observation::identity::{
    MetadataScrubber, ProcessHandle, WindowProcess,
};
use screen_fix_native_observation::StaticLease;

use super::super::pipeline::channel;

use crate::{
    config::{ExecutableIdentity, ResolvedProfile},
    protocol::{QpcTick, ipc::ProcessInstance},
};

const PROCESS_CACHE: usize = 64;
const RESOLUTION_WAIT: Duration = Duration::from_secs(2);
static RESOLVER_ACTIVE: AtomicBool = AtomicBool::new(false);

enum ApprovalMatch {
    Resolved(Option<usize>),
    Canonicalize(ExecutableIdentity),
}

#[derive(Clone, Copy)]
enum ResolutionError {
    ProcessIdentityUnavailable,
    ExecutablePathUnavailable,
}

struct CachedApproval {
    process: ProcessInstance,
    index: Option<usize>,
    not_before: Option<QpcTick>,
}

/// The collector applies the same canonical rule to its own proof (E6).
pub(in crate::platform::windows) fn canonical_executable(path: &Path) -> Option<ExecutableIdentity> {
    ExecutableIdentity::new(&screen_fix_native_observation::identity::canonical_image(path.to_str()?)?).ok()
}

pub(in crate::platform::windows) fn image_name(path: &str) -> Option<String> {
    Path::new(path).file_name()?.to_str().map(str::to_lowercase)
}

fn approval_match(image: &str, approved: &[ExecutableIdentity]) -> Result<ApprovalMatch, ()> {
    let actual = ExecutableIdentity::new(image).map_err(|_| ())?;
    if let Some(index) = approved.iter().position(|entry| *entry == actual) {
        return Ok(ApprovalMatch::Resolved(Some(index)));
    }
    let name = image_name(actual.executable()).ok_or(())?;
    if !approved.iter().any(|entry| image_name(entry.executable()).as_deref() == Some(name.as_str())) {
        return Ok(ApprovalMatch::Resolved(None));
    }
    Ok(ApprovalMatch::Canonicalize(actual))
}

/// Only startup and the path-resolution owner may perform filesystem IO.
pub(in crate::platform::windows) fn approved_index(process: &ProcessHandle, approved: &[ExecutableIdentity]) -> Result<Option<usize>, ()> {
    approved_image_index(&process.image_path().ok_or(())?, approved)
}

pub(in crate::platform::windows) fn approved_image_index(image: &str, approved: &[ExecutableIdentity]) -> Result<Option<usize>, ()> {
    let actual = match approval_match(image, approved)? {
        ApprovalMatch::Resolved(index) => return Ok(index),
        ApprovalMatch::Canonicalize(actual) => actual,
    };
    // Canonicalize potential alternate Win32 spellings. Compare canonical
    // paths exactly because a Windows directory can be case sensitive.
    let actual = canonical_executable(Path::new(actual.executable())).ok_or(())?;
    Ok(approved.iter().position(|entry| *entry == actual))
}

/// Cache only executable authorization for a verified process object. A
/// window handle or the currently foreground app cannot grant authorization
/// for an earlier packet.
pub(in crate::platform::windows) struct ApprovedProcesses<'a> {
    profile: &'a ResolvedProfile,
    cache: VecDeque<CachedApproval>,
    pending: VecDeque<(ProcessInstance, Instant)>,
    requests: Arc<concurrent_queue::ConcurrentQueue<ProcessInstance>>,
    completed: channel::Sender<(ProcessInstance, Result<Option<usize>, ResolutionError>)>,
    owner: Option<thread::JoinHandle<()>>,
    results: channel::Receiver<(ProcessInstance, Result<Option<usize>, ResolutionError>)>,
    stop: Arc<AtomicBool>,
    /// The resolver is blocked or gone (§6.2 row 15). Alternative spellings
    /// stay approval-unknown; no replacement thread is started.
    lost: bool,
    start_failed: bool,
}

impl<'a> ApprovedProcesses<'a> {
    pub fn new(profile: &'a ResolvedProfile) -> Self {
        let (completed, results) = channel::channel(Default::default());
        Self { profile, cache: VecDeque::with_capacity(PROCESS_CACHE), pending: VecDeque::with_capacity(PROCESS_CACHE),
            requests: Arc::new(concurrent_queue::ConcurrentQueue::bounded(channel::CAPACITY)), completed, results,
            stop: Arc::new(AtomicBool::new(false)), owner: None, lost: false, start_failed: false }
    }

    fn start_pending(&mut self) -> Result<(), ()> {
        if self.owner.as_ref().is_some_and(|owner| owner.is_finished()) {
            self.owner.take().expect("finished resolver").join().map_err(|_| ())?;
        }
        if self.owner.is_some() || self.requests.is_empty() { return Ok(()); }
        let Some(lease) = StaticLease::claim(&RESOLVER_ACTIVE) else { return Ok(()) };
        let requests = self.requests.clone();
        let completed = self.completed.clone();
        let stop = self.stop.clone();
        let approved = self.profile.approved_identities().to_vec();
        self.owner = Some(thread::Builder::new().name("executable-path-resolution".into()).spawn(crate::devlog::inherit(move || {
            let _lease = lease;
            while !stop.load(Ordering::Acquire) {
                let Ok(proof) = requests.pop() else { break };
                let index = ProcessHandle::open_instance(proof)
                    .ok_or(ResolutionError::ProcessIdentityUnavailable)
                    .and_then(|process| approved_index(&process, &approved)
                        .map_err(|()| ResolutionError::ExecutablePathUnavailable));
                if stop.load(Ordering::Acquire) { break; }
                completed.send((proof, index));
            }
        })).map_err(|_| ())?);
        Ok(())
    }

    /// Apply resolver results. Returns the number of spellings that could not
    /// be canonicalized (each foreground stays approval-unknown, G) and
    /// whether the resolver was newly lost (L-auxiliary). Neither fails the
    /// context loop (C3).
    pub fn poll(&mut self) -> (u64, bool) {
        let mut unresolved = 0_u64;
        if self.lost { return (0, false); }
        let mut lost = self.start_failed || self.pending.iter().any(|(_, submitted)| submitted.elapsed() >= RESOLUTION_WAIT);
        while !lost {
            match self.results.try_recv() {
                Ok((proof, index)) => {
                    // Both routes have one producer and preserve survivor order.
                    // Earlier outstanding proofs had their replies evicted.
                    if let Some(position) = self.pending.iter().position(|(pending, _)| *pending == proof) {
                        self.pending.drain(..=position);
                    }
                    let index = match index {
                        Ok(index) => index,
                        // A queued candidate may exit or its PID may be reused.
                        // Unknown identity grants nothing and is not a mismatch.
                        Err(ResolutionError::ProcessIdentityUnavailable) => continue,
                        Err(ResolutionError::ExecutablePathUnavailable) => {
                            unresolved = unresolved.saturating_add(1);
                            self.remember(proof, None, None);
                            continue;
                        }
                    };
                    // Without a receipt bound, the approval admits no earlier evidence.
                    let not_before = index.map(|_| super::clock::qpc().unwrap_or(QpcTick(i64::MAX)));
                    self.remember(proof, index, not_before);
                }
                Err(concurrent_queue::PopError::Empty) => break,
                Err(concurrent_queue::PopError::Closed) => {
                    lost = true;
                    break;
                }
            }
        }
        // A request queued as the previous thread exits remains in the queue.
        // Only this owner may start another thread, after observing the exit.
        if !lost { lost = self.start_pending().is_err(); }
        if lost {
            self.stop.store(true, Ordering::Release);
            self.pending.clear();
        }
        let newly = lost && !self.lost;
        self.lost |= lost;
        (unresolved, newly)
    }

    fn remember(&mut self, proof: ProcessInstance, index: Option<usize>, not_before: Option<QpcTick>) {
        if self.cache.len() == PROCESS_CACHE { self.cache.pop_front(); }
        self.cache.push_back(CachedApproval { process: proof, index, not_before });
    }

    pub fn get_at(&mut self, proof: ProcessInstance, receipt: QpcTick) -> Option<&'a ExecutableIdentity> {
        let identity = self.get(proof)?;
        let cached = self.cache.iter().find(|cached| cached.process == proof)?;
        cached.not_before.is_none_or(|boundary| receipt >= boundary).then_some(identity)
    }

    pub fn get(&mut self, proof: ProcessInstance) -> Option<&'a ExecutableIdentity> {
        if proof.pid.get() == std::process::id() || self.profile.approved_identities().is_empty() {
            return None;
        }
        if let Some(cached) = self.cache.iter().find(|cached| cached.process == proof) {
            return cached.index.map(|index| &self.profile.approved_identities()[index]);
        }
        let process = ProcessHandle::open_instance(proof)?;
        let index = match approval_match(&process.image_path()?, self.profile.approved_identities()).ok()? {
            ApprovalMatch::Resolved(index) => index,
            ApprovalMatch::Canonicalize(_) => {
                if !self.lost && !self.start_failed && self.pending.len() < PROCESS_CACHE
                    && !self.pending.iter().any(|(pending, _)| *pending == proof)
                {
                    if let Ok(displaced) = self.requests.force_push(proof) {
                        if let Some(old) = displaced { self.pending.retain(|(pending, _)| *pending != old); }
                        self.pending.push_back((proof, Instant::now()));
                        self.start_failed = self.start_pending().is_err();
                    }
                }
                // Unknown approval remains private. A later result may admit
                // current evidence, never packets from before confirmation.
                return None;
            }
        };
        self.remember(proof, index, None);
        index.map(|index| &self.profile.approved_identities()[index])
    }
}

impl Drop for ApprovedProcesses<'_> {
    fn drop(&mut self) {
        // A blocked filesystem call retains only its own process handle and
        // immutable identities. Input and Stop never join that native call.
        self.stop.store(true, Ordering::Release);
        self.requests.close();
    }
}
