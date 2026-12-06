//! One correction owner per attempt. Capture hands off immutable, verified
//! media; notification callbacks only wake this owner. Final publication still
//! belongs to the package owner after all producers have closed.
use crate::package::diagnostics::cause::technical_error;

mod bundles;
mod images;
mod cache;
pub(super) use images::Progress as ImageProgress;

use std::{fs, io, path::{Path, PathBuf}, sync::{Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering}}, thread, time::{Duration, Instant}};
use serde::{Deserialize, Serialize};
use crate::{package::{journal::StreamSummary, metadata::{MonitorVideo, SelectedSourceKind},
    revocation::{domains::Domain, history::History, journal::{Recorder, Provisional}, raw::Raw, timeline::Span}},
    protocol::{AdmissionEpoch, ClockOrigin, SessionTimeUs, StreamId}, session::AdmissionBoundary};
use super::{context::FramePolicy, controller::WorkerSession, repair};

/// Finite proof dependencies, aggregated without retaining per-image state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WaitFor {
    pub epoch_registration: bool,
    pub history: bool,
    pub fence: Option<SessionTimeUs>,
}
impl WaitFor {
    fn epoch() -> Self { Self { epoch_registration: true, history: false, fence: None } }
    fn history() -> Self { Self { history: true, ..Self::default() } }
    fn time(required: SessionTimeUs, observed: SessionTimeUs, end: Option<SessionTimeUs>) -> Self {
        let required = end.map_or(required, |end| end.min(required));
        Self { epoch_registration: false, history: false, fence: (required > observed).then_some(required) }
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
        self.history |= other.history;
        self.fence = self.fence.into_iter().chain(other.fence).min();
    }
    pub fn pending(self) -> bool { self.epoch_registration || self.history || self.fence.is_some() }
    pub fn reached(self, time: Option<SessionTimeUs>) -> bool {
        self.fence.zip(time).is_some_and(|(required, time)| time >= required)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Revisions { pub registration: u64, pub policy: u64, pub capture: u64, pub history: u64 }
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
struct Registration {
    generation: u64, epoch_revision: u64, closed: bool, in_flight: bool, failed: bool,
}
/// Only registration writers take this gate. Observers and closure only take
/// the short state mutex, so durable preparation cannot stall PNG observation.
struct Transfer<'a> {
    owner: &'a Handle,
    _writer: MutexGuard<'a, ()>,
    generation: u64,
    epoch_revision: u64,
    complete: bool,
}
impl Transfer<'_> {
    fn finish(self, prepared: io::Result<bool>) -> Result<bool, super::ProbeError> {
        match prepared {
            Ok(changed) => {
                if changed { self.commit(); } else { self.unchanged(); }
                Ok(changed)
            },
            Err(error) => {
                // Convert/report once while this transfer still owns the gate
                // and reservation. The original cause wins before abort wakes
                // the correction owner; no io::Error recreation loses details.
                let error = self.owner.failure(error);
                drop(self);
                Err(error)
            },
        }
    }
    fn commit(mut self) {
        #[cfg(test)]
        {
            let hook = self.owner.0.registration_commit.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(hook) = hook { hook(); }
        }
        let mut registry = self.owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        registry.generation = self.generation;
        registry.epoch_revision = self.epoch_revision;
        registry.in_flight = false;
        self.complete = true;
        drop(registry);
        self.owner.wake();
    }
    fn unchanged(mut self) {
        self.owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner).in_flight = false;
        self.complete = true;
        self.owner.wake();
    }
}
impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        if !self.complete {
            let mut registry = self.owner.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            // An uncertain publication must never be adopted by reusing its
            // reserved generation. Closure still drains this failed transfer.
            registry.failed = true;
            registry.in_flight = false;
            drop(registry);
            self.owner.wake();
        }
    }
}
struct Shared {
    root: PathBuf,
    worker: WorkerSession,
    evidence: Recorder<Raw>,
    registration: Mutex<Registration>,
    transfer: Mutex<()>,
    #[cfg(test)]
    registration_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    registration_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    registration_observe: Mutex<Option<std::sync::mpsc::SyncSender<(u64, bool, bool, bool)>>>,
    #[cfg(test)] snapshot_directories: AtomicU64,
    #[cfg(test)] epoch_reads: AtomicU64,
    #[cfg(test)] epoch_reuses: AtomicU64,
    #[cfg(test)] epoch_lookup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    cancel: AtomicBool,
    wake: Arc<super::pipeline::Wake>,
    snapshot_number: AtomicU64,
    capture_revision: AtomicU64,
    history: cache::Control,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Epoch {
    epoch: AdmissionEpoch,
    start: SessionTimeUs,
    source: SelectedSourceKind,
    end: Option<SessionTimeUs>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Registered {
    Epoch { domain: Epoch },
    Bundle { monitor: crate::protocol::MonitorId, segment: crate::protocol::SegmentId },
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
            .map_err(|_| technical_error(io::ErrorKind::Other, "Live correction owner terminated unexpectedly"))??;
        self.handle.0.history.report_operations();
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
    #[cfg(test)]
    pub fn fixture_create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>) -> io::Result<Self> {
        Self::create(root, worker, evidence)
    }
    fn create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>) -> io::Result<Self> {
        let directory = root.join("live_repair");
        fs::create_dir(&directory)?;
        for child in ["epochs", "bundles", "snapshots", "withdrawn_frames", "registrations", "epoch-video", "frame-links", "dirty-video", "work-video", "pending-video", "png-occurrences", "epoch-png", "digest-png", "dirty-png", "work-png", "pending-png", "touched-png"] { fs::create_dir(directory.join(child))?; }
        Ok(Handle(Arc::new(Shared { root: directory, worker: worker.clone(), evidence,
            registration: Mutex::new(Registration { generation: 0, epoch_revision: 0, closed: false, in_flight: false, failed: false }), transfer: Mutex::new(()),
            #[cfg(test)]
            registration_publish: Mutex::new(None),
            #[cfg(test)]
            registration_commit: Mutex::new(None),
            #[cfg(test)]
            registration_observe: Mutex::new(None),
            #[cfg(test)] snapshot_directories: AtomicU64::new(0),
            #[cfg(test)] epoch_reads: AtomicU64::new(0),
            #[cfg(test)] epoch_reuses: AtomicU64::new(0),
            #[cfg(test)] epoch_lookup: Mutex::new(None),
            cancel: AtomicBool::new(false), wake: Arc::new(super::pipeline::Wake::default()), snapshot_number: AtomicU64::new(0), capture_revision: AtomicU64::new(0), history: cache::Control::default() })))
    }

    pub fn wake(&self) { self.0.wake.publish(); }
    fn check(&self) -> io::Result<()> {
        if self.0.cancel.load(Ordering::Acquire) { return Err(technical_error(io::ErrorKind::Other, "Live correction cancelled")); }
        self.0.worker.check_media_repair()
    }
    fn check_snapshot(&self, stop_sensitive: bool) -> io::Result<()> {
        if stop_sensitive && self.0.worker.stop_requested() {
            return Err(technical_error(io::ErrorKind::Interrupted, "Transfer PNG correction to the final owner"));
        }
        if self.0.evidence.failed() { return Err(invalid()); }
        self.check()
    }
    pub fn capture_revision(&self) -> u64 { self.0.capture_revision.load(Ordering::Acquire) }
    pub fn history_revision(&self) -> u64 { self.0.history.revision() }
    pub fn registration_revision(&self) -> u64 {
        self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).epoch_revision
    }
    pub fn revisions(&self, policy: &FramePolicy) -> Revisions {
        Revisions { registration: self.registration_revision(), policy: policy.repair_revision(), capture: self.capture_revision(), history: self.0.history.revision() }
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
    pub fn epoch(&self, opening: AdmissionBoundary, source: SelectedSourceKind, end: Option<SessionTimeUs>) -> Result<(), super::ProbeError> {
        self.check().map_err(|error| self.failure(error))?;
        if end.is_some_and(|end| end < opening.time) { return Err(self.failure(invalid())); }
        let transfer = self.reserve(true).map_err(|error| self.failure(error))?;
        let prepared = (|| -> io::Result<bool> {
            let path = self.0.root.join("epochs").join(format!("{}.json", opening.epoch.0));
            let next = Epoch { epoch: opening.epoch, start: opening.time, source, end };
            if path.try_exists()? {
                let previous: Epoch = read_json(&path)?;
                if previous.epoch != next.epoch || previous.start != next.start || previous.source != next.source
                    || previous.end.zip(next.end).is_some_and(|(a,b)| a != b) { return Err(invalid()); }
                if previous.end.is_some() || next.end.is_none() { return Ok(false); }
            }
            // Initial publication is atomic too: PNG readers do not take the
            // writer gate and must never parse a partially serialized epoch.
            self.publish_registration(&path, &next)?;
            // Only committed generation readers open this complete record.
            // Its durable preparation remains outside the observer mutex.
            write_json(&self.0.root.join("registrations").join(format!("{}.json", transfer.generation)), &Registered::Epoch { domain: next })?;
            Ok(true)
        })();
        if transfer.finish(prepared)? {
            self.0.worker.pipeline_notify().correction_changed();
        }
        Ok(())
    }
    fn publish_registration(&self, path: &Path, value: &impl Serialize) -> io::Result<()> {
        let pending = path.with_extension("pending");
        write_json(&pending, value)?;
        #[cfg(test)]
        {
            let hook = self.0.registration_publish.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(hook) = hook { hook(); }
        }
        super::replace_manifest(&pending, path, || self.check())
    }
    fn reserve(&self, epoch: bool) -> io::Result<Transfer<'_>> {
        let writer = self.0.transfer.lock().unwrap_or_else(PoisonError::into_inner);
        self.check()?;
        let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.closed || registry.failed || registry.in_flight { return Err(invalid()); }
        // All arithmetic precedes irreversible publication. Only this writer
        // can publish a generation until its guard commits or aborts.
        let generation = registry.generation.checked_add(1).ok_or_else(invalid)?;
        let epoch_revision = if epoch { registry.epoch_revision.checked_add(1).ok_or_else(invalid)? }
            else { registry.epoch_revision };
        registry.in_flight = true;
        Ok(Transfer { owner: self, _writer: writer, generation, epoch_revision, complete: false })
    }
    fn registration_state(&self) -> io::Result<(u64, bool)> {
        let registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        let observed = (registry.generation, registry.closed, registry.in_flight, registry.failed);
        let state = if registry.failed { Err(invalid()) }
            else { Ok((registry.generation, registry.closed && !registry.in_flight)) };
        drop(registry);
        #[cfg(test)]
        if let Some(observer) = self.0.registration_observe.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = observer.try_send(observed);
        }
        state
    }
    fn read_epoch(&self, epoch: AdmissionEpoch) -> io::Result<Epoch> {
        self.check_snapshot(false)?;
        let clock = self.0.worker.attempt_clock().ok_or_else(invalid)?.origin;
        // Do not nest the registration and history mutexes. A transfer may
        // replace the epoch file before committing its generation, so both
        // observations must exclude in-flight and closed registration.
        let generation = self.reusable_registration()?;
        if let Some(generation) = generation {
            if let Some(value) = self.0.history.registered_epoch(epoch, generation, clock)? {
                #[cfg(test)]
                {
                    let hook = self.0.epoch_lookup.lock().unwrap_or_else(PoisonError::into_inner).take();
                    if let Some(hook) = hook { hook(); }
                }
                self.check_snapshot(false)?;
                if self.reusable_registration()? == Some(generation) {
                    #[cfg(test)] self.0.epoch_reuses.fetch_add(1, Ordering::Relaxed);
                    #[cfg(feature = "dev-log")]
                    super::video_diagnostics::owner_record(super::video_diagnostics::Stage::HistoryEpochReuse,
                        Duration::ZERO, [0, epoch.0, generation]);
                    return Ok(value);
                }
            }
        }
        #[cfg(test)] self.0.epoch_reads.fetch_add(1, Ordering::Relaxed);
        let value: Epoch = crate::platform::windows::trace_result!(HistoryEpochRead, [0, epoch.0, 0], {
            read_json(&self.0.root.join("epochs").join(format!("{}.json", epoch.0)))
        })?;
        if value.epoch != epoch { return Err(invalid()); }
        self.check_snapshot(false)?;
        if let Some(generation) = generation {
            if self.reusable_registration()? == Some(generation) {
                self.0.history.remember_epoch(value, generation, clock)?;
            }
        }
        Ok(value)
    }
    fn reusable_registration(&self) -> io::Result<Option<u64>> {
        let registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.failed { return Err(invalid()); }
        Ok((!registry.in_flight && !registry.closed).then_some(registry.generation))
    }
    fn snapshot(&self, stop_sensitive: bool) -> io::Result<Snapshot> {
        crate::platform::windows::trace_result!(HistorySnapshot, [0; 3], {
        let check = || self.check_snapshot(stop_sensitive);
        check()?;
        let lease = self.0.worker.media_repair_scope()?;
        let number = self.0.snapshot_number.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .map_err(|_| invalid())?;
        let directory = self.0.root.join("snapshots").join(number.to_string());
        let clock = self.0.worker.attempt_clock().ok_or_else(invalid)?.origin;
        let (generation, _) = self.registration_state()?;
        let prefix = self.0.evidence.snapshot(&|| check())?;
        let fence = clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())?;
        Ok(Snapshot { directory, directory_created: false, fence, prefix, generation, number, clock, _lease: lease, owner: self.clone(), stop_sensitive })
        })
    }
    fn run(&self, policy: &FramePolicy) -> io::Result<()> {
    #[cfg(feature = "dev-log")]
    let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
        let _apartment = super::com_apartment().map_err(repair::video_error)?;
        let _runtime = super::mf::Runtime::initialize().map_err(repair::video_error)?;
        let mut processed = None;
        let mut bundle_progress = bundles::Progress::default();
        let mut waiting = WaitFor::default();
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            // Clear before reading state. Native work may consume park tokens,
            // but a publication during it must remain latched until the next read.
            self.0.wake.take();
            if self.0.cancel.load(Ordering::Acquire) { return Err(technical_error(io::ErrorKind::Other, "Live correction cancelled")); }
            let observation = self.observe(policy)?;
            let (generation, closing) = self.registration_state()?;
            let revision = (generation, closing, observation.revisions);
            if waiting.pending() { self.check()?; }
            if generation != 0 && (processed != Some(revision) || waiting.reached(observation.time) || bundles::dirty_pending(self)?) {
                let snapshot = self.snapshot(false)?;
                waiting = crate::platform::windows::trace_result!(BundleCorrection, [0, generation, snapshot.number], {
                    bundles::process(self, &snapshot, generation, &mut bundle_progress)
                })?;
                #[cfg(feature = "dev-log")]
                super::video_diagnostics::observe_wait(waiting, [0, generation, snapshot.number]);
                processed = Some(revision);
                let latest = self.observe(policy)?;
                let current = self.registration_state()? == (generation,closing) && latest.revisions == observation.revisions;
                bundles::finish_pass(self,current)?;
                if closing && !waiting.pending() && current && bundles::drained(self)? { return Ok(()); }
                if !current || !waiting.history && bundles::dirty_pending(self)? { continue; }
            } else if closing && generation == 0 { return Ok(()); }
            let deadline = self.deadline(waiting)?.into_iter()
                .chain(self.0.worker.media_repair_wait_deadline().filter(|_| waiting.pending())).min();
            {
                #[cfg(feature = "dev-log")]
                let _park = super::video_diagnostics::owner_span(super::video_diagnostics::Stage::RepairPark, [0; 3]);
                self.0.wake.wait(deadline);
            }
        }
    }
}
struct Snapshot { directory: PathBuf, directory_created: bool, fence: SessionTimeUs, prefix: Provisional<Raw>, generation: u64, number: u64, clock: ClockOrigin,
    _lease: super::controller::MediaRepairLease, owner: Handle, stop_sensitive: bool }
impl Snapshot {
    // Only the PNG occurrence reduction needs snapshot-local files. Preserve
    // unique naming without creating or removing a directory for read-only work.
    fn prepare_directory(&mut self) -> io::Result<()> {
        self.check()?;
        if !self.directory_created {
            crate::platform::windows::trace_result!(HistorySnapshotDirectory, [0, 0, self.number], {
                fs::create_dir(&self.directory)
            })?;
            // Own cleanup only after successful creation, never on AlreadyExists.
            self.directory_created = true;
            #[cfg(test)] self.owner.0.snapshot_directories.fetch_add(1, Ordering::Relaxed);
        }
        self.check()
    }
    fn prepare_history(&self) -> io::Result<WaitFor> {
        let mut refreshed: Option<Snapshot> = None;
        loop {
            let selected = refreshed.as_ref().unwrap_or(self);
            match self.owner.0.history.prepare(&self.owner,&selected.prefix,selected.generation,selected.number,selected.clock,&|| selected.check())? {
                cache::Resolution::Adopted => return Ok(WaitFor::default()),
                cache::Resolution::Pending(wait) => return Ok(wait),
                cache::Resolution::RefreshSnapshot => refreshed = Some(self.owner.snapshot(self.stop_sensitive)?),
                cache::Resolution::Ready(_) => return Err(invalid()),
            }
        }
    }
    fn check(&self) -> io::Result<()> { self.owner.check_snapshot(self.stop_sensitive) }

    fn history(&self, owner: &Handle, epoch: AdmissionEpoch, fence: SessionTimeUs, positive: Option<crate::package::revocation::timeline::Bounds>) -> io::Result<cache::Lookup> {
        let maximum = fence.min(self.fence);
        let mut refreshed: Option<Snapshot> = None;
        loop {
            let selected = refreshed.as_ref().unwrap_or(self);
            selected.check()?;
            let domain = owner.read_epoch(epoch)?;
            let end = domain.end.map_or(maximum, |end| end.min(maximum)).min(selected.fence);
            let span = Span::new(domain.start, end).ok_or_else(invalid)?;
            match owner.0.history.history(owner, &selected.prefix, selected.generation, selected.number, selected.clock,
                Domain { epoch: domain.epoch.0, span, source: domain.source }, positive, &|| selected.check())? {
                cache::Resolution::Ready(history) => return Ok(cache::Lookup::Ready(history)),
                cache::Resolution::Pending(wait) => return Ok(cache::Lookup::Pending(wait)),
                cache::Resolution::Adopted => return Err(invalid()),
                cache::Resolution::RefreshSnapshot => {
                    // Another existing owner acknowledged a newer prefix.
                    // Retry the WHOLE snapshot now, not a backwards Store
                    // advance or a wait requiring another producer event.
                    // Keep the original finite media fence and caller's old
                    // observed revisions, so arrivals remain dirty afterward.
                    refreshed = Some(owner.snapshot(self.stop_sensitive)?);
                }
            }
        }
    }

}
impl Drop for Snapshot {
    fn drop(&mut self) {
        // Metadata cleanup also transfers at Stop; do not make a producer wait
        // for removal of a partially built external-sort directory.
        if self.directory_created && (!self.stop_sensitive || !self.owner.0.worker.stop_requested()) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}

pub(super) fn image_withdrawn(root: &Path, id: crate::protocol::FrameId) -> io::Result<bool> {
    images::withdrawn(root, id)
}
fn invalid() -> io::Error { technical_error(io::ErrorKind::Other, "Inconsistent live correction ownership or provenance") }
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_reader(fs::File::open(path)?).map_err(io::Error::other)
}
// Keep the existing helpers and IO order. Only diagnostic span selection
// depends on the fixed descriptor name; no paths or document contents are logged.
#[cfg(feature = "dev-log")]
#[derive(Clone, Copy)]
enum JsonPhase { Create, Write, Sync, Replace }
#[cfg(feature = "dev-log")]
fn json_timing(path: &Path, phase: JsonPhase) -> super::video_diagnostics::Span {
    use super::video_diagnostics::{owner_span, Stage};
    use JsonPhase::*;
    let stage = match (path.file_stem().and_then(|name| name.to_str()), phase) {
        (Some("STATE"), Create) => Stage::StateJsonCreate,
        (Some("STATE"), Write) => Stage::StateJsonWrite,
        (Some("STATE"), Sync) => Stage::StateJsonSync,
        (Some("STATE"), Replace) => Stage::StateJsonReplace,
        (Some("DEPENDENCY"), Create) => Stage::DependencyJsonCreate,
        (Some("DEPENDENCY"), Write) => Stage::DependencyJsonWrite,
        (Some("DEPENDENCY"), Sync) => Stage::DependencyJsonSync,
        (Some("DEPENDENCY"), Replace) => Stage::DependencyJsonReplace,
        (_, Create) => Stage::RepairJsonCreate,
        (_, Write) => Stage::RepairJsonWrite,
        (_, Sync) => Stage::RepairJsonSync,
        (_, Replace) => Stage::RepairJsonReplace,
    };
    owner_span(stage, [0; 3])
}
macro_rules! json_phase {
    ($path:expr, $phase:ident, $body:block) => {{
        #[cfg(feature = "dev-log")]
        let mut trace = json_timing($path, JsonPhase::$phase);
        let result = (|| $body)();
        #[cfg(feature = "dev-log")]
        trace.outcome(if result.is_ok() { 1 } else { 2 });
        result
    }};
}
fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    use std::io::Write;
    let mut file = json_phase!(path, Create, { fs::File::create_new(path) })?;
    json_phase!(path, Write, {
        serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
        file.write_all(b"\n")
    })?;
    json_phase!(path, Sync, { file.sync_all() })
}
fn replace_json(path: &Path, value: &impl Serialize, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    let temporary = path.with_extension("pending");
    write_json(&temporary, value)?;
    json_phase!(path, Replace, { super::replace_manifest(&temporary, path, check) })
}

#[cfg(test)]
pub(super) mod tests;
