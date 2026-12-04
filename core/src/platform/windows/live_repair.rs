//! One correction owner per attempt. Capture hands off immutable, verified
//! media; notification callbacks only wake this owner. Final publication still
//! belongs to the package owner after all producers have closed.
mod bundles;
mod images;

use std::{fs, io, path::{Path, PathBuf}, sync::{Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering}}, thread, time::{Duration, Instant}};
use serde::{Deserialize, Serialize};
use crate::{package::{journal::StreamSummary, metadata::{MonitorVideo, SelectedSourceKind},
    revocation::{domains::{Domain, Domains}, history::History, journal::{Recorder, SourceOrder}, raw::Raw, timeline::Span}},
    protocol::{AdmissionEpoch, SessionTimeUs, StreamId}, session::AdmissionBoundary};
use super::{context::FramePolicy, controller::WorkerSession, repair};

/// Finite proof dependencies, aggregated without retaining per-image state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WaitFor {
    pub epoch_registration: bool,
    pub fence: Option<SessionTimeUs>,
}
impl WaitFor {
    fn epoch() -> Self { Self { epoch_registration: true, fence: None } }
    fn time(required: SessionTimeUs, observed: SessionTimeUs, end: Option<SessionTimeUs>) -> Self {
        let required = end.map_or(required, |end| end.min(required));
        Self { epoch_registration: false, fence: (required > observed).then_some(required) }
    }
    fn image(latest: SessionTimeUs, observed: SessionTimeUs, end: Option<SessionTimeUs>) -> io::Result<Self> {
        let required = match end {
            Some(end) if end <= latest => end,
            _ => SessionTimeUs(latest.0.checked_add(1).ok_or_else(invalid)?),
        };
        Ok(Self::time(required, observed, end))
    }
    fn merge(&mut self, other: Self) {
        self.epoch_registration |= other.epoch_registration;
        self.fence = self.fence.into_iter().chain(other.fence).min();
    }
    pub fn pending(self) -> bool { self.epoch_registration || self.fence.is_some() }
    pub fn reached(self, time: Option<SessionTimeUs>) -> bool {
        self.fence.zip(time).is_some_and(|(required, time)| time >= required)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Revisions { pub registration: u64, pub policy: u64, pub capture: u64 }
#[derive(Clone, Copy)]
pub(super) struct Observation { pub revisions: Revisions, pub time: Option<SessionTimeUs> }
#[derive(Clone, Copy)]
pub(super) struct PendingProof { pub observed: Revisions, pub wait: WaitFor }
impl PendingProof {
    pub fn ready(self, observation: Observation) -> bool {
        self.observed != observation.revisions || self.wait.reached(observation.time)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Permission { Decided(bool), Pending(WaitFor) }
impl Permission {
    // Video selection keeps its existing conservative pending-source handling.
    pub fn decision(self) -> Option<bool> {
        match self { Self::Decided(allowed) => Some(allowed), Self::Pending(_) => None }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageCorrection { Complete, Pending(WaitFor), Stopped }

#[derive(Clone)]
pub(super) struct Handle(Arc<Shared>);
struct Registration { generation: u64, epoch_revision: u64, closed: bool }
struct Shared {
    root: PathBuf,
    worker: WorkerSession,
    evidence: Recorder<Raw>,
    registration: Mutex<Registration>,
    cancel: AtomicBool,
    wake: Arc<super::pipeline::Wake>,
    snapshot_number: AtomicU64,
    capture_revision: AtomicU64,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Epoch {
    epoch: AdmissionEpoch,
    start: SessionTimeUs,
    source: SelectedSourceKind,
    end: Option<SessionTimeUs>,
}

pub(super) struct Owner {
    handle: Handle,
    join: Option<thread::JoinHandle<io::Result<()>>>,
}
impl Owner {
    pub fn start(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>, policy: FramePolicy) -> io::Result<Self> {
        let handle = Handle::create(root, worker, evidence)?;
        let target = handle.clone();
        let join = thread::Builder::new().name("live-media-repair".into()).spawn(move || {
            target.0.wake.bind();
            target.0.worker.pipeline_notify().connect_repair(&target.0.wake);
            let result = target.run(&policy);
            if let Err(error) = &result && !target.0.cancel.load(Ordering::Acquire) {
                let error = crate::CaptureError::owned(crate::package::diagnostics::FailureComponent::Video,
                    "Correct recording while capturing", error.raw_os_error(), error.to_string());
                target.0.worker.report_fault(crate::session::fault::FaultReport::attempt(&error));
            }
            result
        })?;
        Ok(Self { handle, join: Some(join) })
    }
    pub fn handle(&self) -> Handle { self.handle.clone() }
    /// Call after capture, video, PNG and their journals have joined. The
    /// package owner has entered post-capture repair before waiting here.
    pub fn finish(&mut self, video: &mut [MonitorVideo],
        streams: &mut std::collections::BTreeMap<StreamId, StreamSummary>) -> io::Result<()> {
        {
            let mut registry = self.handle.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            registry.closed = true;
        }
        self.handle.wake();
        self.join.take().ok_or_else(invalid)?.join()
            .map_err(|_| io::Error::other("Live correction owner terminated unexpectedly"))??;
        bundles::install(&self.handle, video, streams)
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            self.handle.0.cancel.store(true, Ordering::Release);
            // Make the same cancellation visible inside the reused codec
            // scheduler, not just between bundle operations.
            let error = super::unavailable("Live correction ownership ended before final handoff")
                .to_error(crate::package::diagnostics::FailureComponent::Video);
            if self.handle.0.worker.started() && !self.handle.0.worker.attempt_failed() {
                self.handle.0.worker.report_fault(crate::session::fault::FaultReport::attempt(&error));
            }
            self.handle.wake();
            let _ = join.join();
        }
    }
}
impl Handle {
    fn create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>) -> io::Result<Self> {
        let directory = root.join("live_repair");
        fs::create_dir(&directory)?;
        for child in ["epochs", "bundles", "snapshots", "withdrawn_frames"] { fs::create_dir(directory.join(child))?; }
        Ok(Handle(Arc::new(Shared { root: directory, worker: worker.clone(), evidence,
            registration: Mutex::new(Registration { generation: 0, epoch_revision: 0, closed: false }), cancel: AtomicBool::new(false), wake: Arc::new(super::pipeline::Wake::default()), snapshot_number: AtomicU64::new(0), capture_revision: AtomicU64::new(0) })))
    }

    pub fn wake(&self) { self.0.wake.publish(); }
    fn check(&self) -> io::Result<()> {
        if self.0.cancel.load(Ordering::Acquire) { return Err(io::Error::other("Live correction cancelled")); }
        self.0.worker.check_media_repair()
    }
    fn check_snapshot(&self, stop_sensitive: bool) -> io::Result<()> {
        if stop_sensitive && self.0.worker.stop_requested() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer PNG correction to the final owner"));
        }
        self.check()
    }
    pub fn capture_revision(&self) -> u64 { self.0.capture_revision.load(Ordering::Acquire) }
    pub fn registration_revision(&self) -> u64 {
        self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).epoch_revision
    }
    pub fn revisions(&self, policy: &FramePolicy) -> Revisions {
        Revisions { registration: self.registration_revision(), policy: policy.repair_revision(), capture: self.capture_revision() }
    }
    pub fn observe(&self, policy: &FramePolicy) -> io::Result<Observation> {
        let revisions = self.revisions(policy);
        let time = self.0.worker.attempt_clock().map(|clock|
            clock.origin.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())).transpose()?;
        Ok(Observation { revisions, time })
    }
    pub fn check_wait(&self) -> io::Result<()> { self.check() }
    pub fn deadline(&self, wait: WaitFor) -> io::Result<Option<Instant>> {
        let Some(required) = wait.fence else { return Ok(None); };
        let clock = self.0.worker.attempt_clock().ok_or_else(invalid)?.origin;
        let observed = clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())?;
        // Session time is rounded down to microseconds. The integral remaining
        // interval therefore rounds the wait up, never authorizing an early proof.
        let micros = u64::try_from((i128::from(required.0) - i128::from(observed.0)).max(0)).map_err(|_| invalid())?;
        Instant::now().checked_add(Duration::from_micros(micros)).map(Some).ok_or_else(invalid)
    }
    fn root(&self) -> &Path { self.0.root.parent().expect("attempt-local correction directory") }
    pub fn epoch(&self, opening: AdmissionBoundary, source: SelectedSourceKind, end: Option<SessionTimeUs>) -> io::Result<()> {
        self.check()?;
        if end.is_some_and(|end| end < opening.time) { return Err(invalid()); }
        let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.closed { return Err(io::Error::other("Correction registration is closed")); }
        let path = self.0.root.join("epochs").join(format!("{}.json", opening.epoch.0));
        let next = Epoch { epoch: opening.epoch, start: opening.time, source, end };
        if path.exists() {
            let previous: Epoch = read_json(&path)?;
            if previous.epoch != next.epoch || previous.start != next.start || previous.source != next.source
                || previous.end.zip(next.end).is_some_and(|(a,b)| a != b) { return Err(invalid()); }
            if previous.end.is_some() || next.end.is_none() { return Ok(()); }
            replace_json(&path, &next, &|| self.check())?;
        } else { write_json(&path, &next)?; }
        registry.generation = registry.generation.checked_add(1).ok_or_else(invalid)?;
        registry.epoch_revision = registry.epoch_revision.checked_add(1).ok_or_else(invalid)?;
        drop(registry);
        self.0.worker.pipeline_notify().correction_changed();
        self.wake();
        Ok(())
    }
    fn read_epoch(&self, epoch: AdmissionEpoch) -> io::Result<Epoch> {
        let value: Epoch = read_json(&self.0.root.join("epochs").join(format!("{}.json", epoch.0)))?;
        if value.epoch != epoch { return Err(invalid()); }
        Ok(value)
    }
    fn snapshot(&self, stop_sensitive: bool) -> io::Result<Snapshot> {
        let check = || self.check_snapshot(stop_sensitive);
        check()?;
        let lease = self.0.worker.media_repair_scope()?;
        let number = self.0.snapshot_number.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .map_err(|_| invalid())?;
        let directory = self.0.root.join("snapshots").join(number.to_string());
        fs::create_dir(&directory)?;
        let clock = self.0.worker.attempt_clock().ok_or_else(invalid)?.origin;
        let prefix = self.0.evidence.snapshot(&|| check())?;
        let fence = clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())?;
        let normalized = prefix.normalize(clock, &directory.join("accepted.jsonl"), || check())?;
        let source = normalized.sources_checked(&directory.join("sources"), &|| check())?;
        Ok(Snapshot { directory, fence, source, _lease: lease, owner: self.clone(), stop_sensitive })
    }
    fn run(&self, policy: &FramePolicy) -> io::Result<()> {
        let _apartment = super::com_apartment().map_err(repair::video_error)?;
        let _runtime = super::mf::Runtime::initialize().map_err(repair::video_error)?;
        let mut processed = None;
        let mut waiting = WaitFor::default();
        loop {
            // Clear before reading state. Native work may consume park tokens,
            // but a publication during it must remain latched until the next read.
            self.0.wake.take();
            if self.0.cancel.load(Ordering::Acquire) { return Err(io::Error::other("Live correction cancelled")); }
            let observation = self.observe(policy)?;
            let (generation, closing) = {
                let registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
                (registry.generation, registry.closed)
            };
            let revision = (generation, closing, observation.revisions);
            if waiting.pending() { self.check()?; }
            if generation != 0 && (processed != Some(revision) || waiting.reached(observation.time)) {
                let snapshot = self.snapshot(false)?;
                waiting = bundles::process(self, &snapshot, generation)?;
                processed = Some(revision);
                // A closure observed before this snapshot fixes the producer
                // set. Later foreground notices belong to final sealed repair.
                if closing && !waiting.pending() { return Ok(()); }
            } else if closing && generation == 0 { return Ok(()); }
            let deadline = self.deadline(waiting)?.into_iter()
                .chain(self.0.worker.media_repair_wait_deadline().filter(|_| waiting.pending())).min();
            self.0.wake.wait(deadline);
        }
    }
}
struct Snapshot { directory: PathBuf, fence: SessionTimeUs, source: SourceOrder,
    _lease: super::controller::MediaRepairLease, owner: Handle, stop_sensitive: bool }
impl Snapshot {
    fn check(&self) -> io::Result<()> { self.owner.check_snapshot(self.stop_sensitive) }

    fn history(&self, owner: &Handle, epoch: AdmissionEpoch, fence: SessionTimeUs, directory: &Path) -> io::Result<History> {
        self.check()?;
        let epoch = owner.read_epoch(epoch)?;
        let end = epoch.end.map_or(fence, |end| end.min(fence)).min(self.fence);
        let span = Span::new(epoch.start, end).ok_or_else(invalid)?;
        fs::create_dir_all(directory)?;
        let domain = Domains::snapshot(Domain { epoch: epoch.epoch.0, span, source: epoch.source },
            &directory.join("domain"), &|| self.check())?;
        History::build(domain, self.source.clone(), &directory.join("index"), &|| self.check())
    }
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        // Metadata cleanup also transfers at Stop; do not make a producer wait
        // for removal of a partially built external-sort directory.
        if !self.stop_sensitive || !self.owner.0.worker.stop_requested() {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}

pub(super) fn image_withdrawn(root: &Path, id: crate::protocol::FrameId) -> io::Result<bool> {
    images::withdrawn(root, id)
}
fn invalid() -> io::Error { io::Error::other("Inconsistent live correction ownership or provenance") }
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_reader(fs::File::open(path)?).map_err(io::Error::other)
}
fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::File::create_new(path)?;
    serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()
}
fn replace_json(path: &Path, value: &impl Serialize, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    let temporary = path.with_extension("pending");
    write_json(&temporary, value)?;
    super::replace_manifest(&temporary, path, check)
}

#[cfg(test)]
pub(super) mod tests;
