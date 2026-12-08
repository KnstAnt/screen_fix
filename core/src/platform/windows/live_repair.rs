//! History/metadata owns the native evidence cursor and lifecycle transitions.
//! Video and PNG receive independent bounded updates and correct their own media.
//! Final publication belongs to the package owner after both workers have joined.
use crate::package::diagnostics::cause::technical_error;

mod bundles;
mod images;
mod cache;
pub(super) use images::Progress as ImageProgress;
pub(super) use bundles::Prepared;

use std::{fs, io, path::{Path, PathBuf}, sync::{Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering}}, thread, time::{Duration, Instant}};
use serde::{Deserialize, Serialize};
use crate::{package::{journal::StreamSummary, metadata::{MonitorVideo, SelectedSourceKind},
    revocation::{domains::Domain, journal::{Recorder, Provisional}, raw::Raw, timeline::Span}},
    protocol::{AdmissionEpoch, ClockOrigin, SessionTimeUs, StreamId}};
#[cfg(test)]
use crate::session::AdmissionBoundary;
use super::{context::FramePolicy, controller::WorkerSession, repair};

/// Finite proof dependencies, aggregated without retaining per-image state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WaitFor {
    pub epoch_registration: bool,
    pub fence: Option<SessionTimeUs>,
}
impl WaitFor {
    fn epoch() -> Self { Self { epoch_registration: true, fence: None } }
    fn time(required: SessionTimeUs, observed: SessionTimeUs, end: Option<SessionTimeUs>) -> Self {
        let required = end.map_or(required, |end| end.min(required));
        let fence = (required > observed).then_some(required);
        // Closing an open epoch can bring a pending fence forward.
        Self { epoch_registration: end.is_none() && fence.is_some(), fence }
    }
    fn capture(latest: SessionTimeUs, observed: SessionTimeUs, end: Option<SessionTimeUs>) -> io::Result<Self> {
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
pub(super) struct Revisions { pub policy: u64, pub capture: u64 }
#[derive(Clone, Copy)]
pub(super) struct Observation { pub revisions: Revisions, pub time: Option<SessionTimeUs> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageCorrection { Complete, Pending(WaitFor), Stopped }

#[derive(Clone)]
pub(super) struct Handle(Arc<Shared>);
struct Registration {
    withdrawals: Withdrawals,
    closed: bool,
    #[cfg(test)] fixture_failed: bool,
    #[cfg(test)] fixture_epochs: Epochs,
    frames: Option<crate::package::journal::ReadablePrefix>,
    frames_version: u64,
    applying: bool,
    media: std::collections::BTreeMap<crate::protocol::MonitorId, bundles::MonitorMedia>,
}
#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
struct Epochs {
    entries: std::collections::BTreeMap<AdmissionEpoch, RegisteredEpoch>,
    revision: u64,
    changes: Option<cache::Changes>,
}
impl Epochs {
    fn apply(&mut self, next: Epoch) -> io::Result<Option<RegisteredEpoch>> {
        if next.epoch.0 == 0 || next.end.is_some_and(|end| end < next.start) { return Err(invalid()); }
        if let Some(entry) = self.entries.get(&next.epoch) {
            let previous = entry.value;
            if previous.start != next.start || previous.source != next.source
                || previous.end.zip(next.end).is_some_and(|(a, b)| a != b) {
                return Err(invalid());
            }
            if previous.end.is_some() || next.end.is_none() { return Ok(None); }
        }
        use std::ops::Bound::{Excluded, Unbounded};
        let previous = self.entries.range(..next.epoch).next_back();
        let following = self.entries.range((Excluded(next.epoch), Unbounded)).next();
        if previous.is_some_and(|(_, prior)| prior.value.end.unwrap_or(prior.value.start) > next.start)
            || following.is_some_and(|(_, after)| next.end.is_none_or(|end| end > after.value.start)) {
            return Err(invalid());
        }
        let revision = self.revision.checked_add(1).ok_or_else(invalid)?;
        let entry = self.entries.entry(next.epoch)
            .and_modify(|entry| { entry.value = next; entry.updated = revision; })
            .or_insert(RegisteredEpoch { value: next, opened: revision, updated: revision });
        self.revision = revision;
        Ok(Some(*entry))
    }

    fn receive(&mut self, update: RepairUpdate) {
        let change = match update {
            RepairUpdate::Epoch(entry) => {
                self.entries.insert(entry.value.epoch, entry);
                self.revision = entry.updated;
                cache::Changes::registration(entry.updated)
            }
            RepairUpdate::History(change) => change,
        };
        cache::Changes::include(&mut self.changes, change);
    }

    fn get(&self, epoch: AdmissionEpoch) -> Option<Epoch> {
        self.entries.get(&epoch).map(|entry| entry.value)
            .filter(|value| value.end.is_some() || self.entries.last_key_value().is_some_and(|(last, _)| *last == epoch))
    }
}
struct Shared {
    root: PathBuf,
    worker: WorkerSession,
    evidence: Recorder<Raw>,
    registration: Mutex<Registration>,
    png_updates: std::sync::OnceLock<super::pipeline::channel::Sender<RepairUpdate>>,
    install: super::pipeline::channel::Sender<Prepared>,
    #[cfg(test)] fixture_frames: Mutex<Option<crate::package::journal::JournalFile>>,
    cancel: AtomicBool,
    wake: Arc<super::pipeline::Wake>,
    history_wake: Arc<super::pipeline::Wake>,
    #[cfg(any(test, feature = "dev-log"))]
    snapshot_number: AtomicU64,
    capture_revision: AtomicU64,
}
#[derive(Clone, Copy)]
enum RepairUpdate {
    Epoch(RegisteredEpoch),
    History(cache::Changes),
}

// An admission is registered once and may subsequently be closed once.
#[derive(Clone, Copy)]
struct RegisteredEpoch { value: Epoch, opened: u64, updated: u64 }

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Epoch {
    pub(super) epoch: AdmissionEpoch,
    pub(super) start: SessionTimeUs,
    pub(super) source: SelectedSourceKind,
    pub(super) end: Option<SessionTimeUs>,
}

pub(super) struct Owner {
    pub(super) epochs: super::pipeline::channel::Sender<Epoch>,
    handle: Handle,
    join: Option<thread::JoinHandle<io::Result<()>>>,
    history: Option<thread::JoinHandle<io::Result<()>>>,
}
impl Owner {
    pub fn start(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>, policy: FramePolicy,
        install: super::pipeline::channel::Sender<Prepared>) -> io::Result<Self> {
        let handle = Handle::create(root, worker, evidence, install)?;
        let (epochs, transitions) = super::pipeline::channel::channel(handle.0.history_wake.clone());
        let (video, updates) = super::pipeline::channel::channel(handle.0.wake.clone());
        let video_policy = policy.clone();
        let target = handle.clone();
        let join = thread::Builder::new().name("live-media-repair".into()).spawn(move || {
            target.0.wake.bind();
            target.0.worker.pipeline_notify().connect_repair(&target.0.wake);
            target.report_result(target.run(&video_policy, updates))
        })?;
        let mut owner = Self { handle, epochs, join: Some(join), history: None };
        let target = owner.handle.clone();
        owner.history = Some(thread::Builder::new().name("history-metadata".into()).spawn(move || {
            target.0.history_wake.bind();
            target.report_result(target.run_history(&policy, transitions, video))
        })?);
        Ok(owner)
    }

    pub fn handle(&self) -> Handle { self.handle.clone() }
    /// Call after capture, video, PNG and their journals have joined. The
    /// package owner has entered post-capture repair before waiting here.
    pub fn finish(&mut self, video: &mut [MonitorVideo],
        streams: &mut std::collections::BTreeMap<StreamId, StreamSummary>, frames: crate::package::journal::JournalFile) -> io::Result<Withdrawals> {
        {
            let mut registry = self.handle.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            registry.closed = true;
        }
        self.handle.wake();
        self.handle.0.history_wake.publish();
        let join = |thread: Option<thread::JoinHandle<io::Result<()>>>| thread.ok_or_else(invalid)?
            .join().map_err(|_| technical_error(io::ErrorKind::Other, "Correction worker terminated unexpectedly"))?;
        let history = join(self.history.take());
        let video_result = join(self.join.take());
        history.and(video_result)?;
        // Video has collected the published segments and all live readers have joined.
        let (withdrawals, retired) = {
            let mut registry = self.handle.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            (std::mem::take(&mut registry.withdrawals), std::mem::take(&mut registry.media))
        };
        drop(retired);
        for monitor in video {
            monitor.repaired_samples = Some(monitor.segments.iter().try_fold(0_u64, |sum, segment|
                sum.checked_add(segment.frame_count).ok_or_else(invalid))?);
        }
        streams.insert(StreamId::Frames, frames.finish().map_err(io::Error::other)?);
        // Closed repair reads the canonical package and the transferred withdrawal ranges.
        fs::remove_dir_all(&self.handle.0.root)?;
        Ok(withdrawals)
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
            self.handle.0.history_wake.publish();
            if let Some(history) = self.history.take() { let _ = history.join(); }
            let _ = join.join();
        }
    }
}
impl Handle {
    #[cfg(test)]
    pub fn fixture_create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>) -> io::Result<Self> {
        Self::create(root, worker, evidence, super::pipeline::channel::channel(Default::default()).0)
    }
    fn create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>, install: super::pipeline::channel::Sender<Prepared>) -> io::Result<Self> {
        let directory = root.join("live_repair");
        fs::create_dir(&directory)?;
        Ok(Handle(Arc::new(Shared { root: directory, worker: worker.clone(), evidence, install,
            registration: Mutex::new(Registration { withdrawals: Default::default(), #[cfg(test)] fixture_epochs: Default::default(), closed: false, #[cfg(test)] fixture_failed: false, frames: None, frames_version: 0, applying: false, media: Default::default() }),
            png_updates: Default::default(),
            #[cfg(test)] fixture_frames: Mutex::new(None),
            cancel: AtomicBool::new(false), wake: Arc::new(super::pipeline::Wake::default()), history_wake: Default::default(),
            #[cfg(any(test, feature = "dev-log"))]
            snapshot_number: AtomicU64::new(0), capture_revision: AtomicU64::new(0) })))
    }

    fn submit(&self, job: Prepared) -> io::Result<()> {
        {
            let mut state = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            if state.applying { return Err(invalid()); }
            state.applying = true;
        }
        match self.0.install.send_counted(job, |_| ()) {
            super::pipeline::channel::Delivery::Queued => Ok(()),
            super::pipeline::channel::Delivery::Closed if self.0.worker.stop_requested() => Ok(()),
            _ => Err(technical_error(io::ErrorKind::BrokenPipe, "The prepared Frames correction was not delivered")),
        }
    }

    fn applying(&self) -> bool {
        self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).applying
    }
    pub fn history_changed(&self) { self.0.history_wake.publish(); }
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
    #[cfg(test)]
    pub fn fixture_registration_revision(&self) -> u64 {
        self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).fixture_epochs.revision
    }
    pub fn attempt_origin(&self) -> Option<ClockOrigin> { self.0.worker.attempt_origin() }
    pub fn revisions(&self, policy: &FramePolicy) -> Revisions {
        Revisions { policy: policy.repair_revision(), capture: self.capture_revision() }
    }
    pub fn observe(&self, policy: &FramePolicy) -> io::Result<Observation> {
        let revisions = self.revisions(policy);
        let time = self.attempt_origin().map(|clock|
            clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())).transpose()?;
        Ok(Observation { revisions, time })
    }
    pub fn check_wait(&self) -> io::Result<()> { self.check() }
    pub fn deadline(&self, wait: WaitFor) -> io::Result<Option<Instant>> {
        let Some(required) = wait.fence else { return Ok(None); };
        let clock = self.attempt_origin().ok_or_else(invalid)?;
        let observed = clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())?;
        // Session time is rounded down to microseconds. The integral remaining
        // interval therefore rounds the wait up, never authorizing an early proof.
        let micros = u64::try_from((i128::from(required.0) - i128::from(observed.0)).max(0)).map_err(|_| invalid())?;
        Instant::now().checked_add(Duration::from_micros(micros)).map(Some).ok_or_else(invalid)
    }
    fn root(&self) -> &Path { self.0.root.parent().expect("attempt-local correction directory") }
    #[cfg(test)]
    pub fn fixture_epoch(&self, opening: AdmissionBoundary, source: SelectedSourceKind, end: Option<SessionTimeUs>) -> Result<(), super::ProbeError> {
        self.check().map_err(|error| self.failure(error))?;
        if end.is_some_and(|end| end < opening.time) { return Err(self.failure(invalid())); }
        let next = Epoch { epoch: opening.epoch, start: opening.time, source, end };
        let result = {
            let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            if registry.closed || registry.fixture_failed { Err(invalid()) } else {
                let result = registry.fixture_epochs.apply(next);
                if let Ok(Some(entry)) = &result {
                    cache::Changes::include(&mut registry.fixture_epochs.changes, cache::Changes::registration(entry.updated));
                }
                if result.is_err() { registry.fixture_failed = true; }
                result
            }
        };
        match result {
            Ok(None) => Ok(()),
            Ok(Some(entry)) => {
                if let Some(output) = self.0.png_updates.get() { output.send(RepairUpdate::Epoch(entry)); }
                self.wake();
                self.0.worker.pipeline_notify().correction_changed();
                Ok(())
            }
            Err(error) => {
                let error = self.failure(error);
                self.wake();
                Err(error)
            }
        }
    }
    #[cfg(test)]
    fn fixture_registration_state(&self) -> io::Result<(u64, bool)> {
        let registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.fixture_failed { Err(invalid()) } else { Ok((registry.fixture_epochs.revision, registry.closed)) }
    }
    #[cfg(test)]
    fn fixture_epoch_value(&self, epoch: AdmissionEpoch) -> io::Result<Epoch> {
        self.0.registration.lock().unwrap().fixture_epochs.get(epoch)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
    fn snapshot(&self, stop_sensitive: bool) -> io::Result<Snapshot> {
        crate::platform::windows::trace_result!(HistorySnapshot, [0; 3], {
        let check = || self.check_snapshot(stop_sensitive);
        check()?;
        let lease = self.0.worker.media_repair_scope()?;
        #[cfg(any(test, feature = "dev-log"))]
        let _number = self.0.snapshot_number.fetch_add(1, Ordering::Relaxed);
        let clock = self.attempt_origin().ok_or_else(invalid)?;
        let prefix = self.0.evidence.snapshot(crate::package::journal::Flush::Buffered, &|| check())?;
        let fence = clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())?;
        Ok(Snapshot { fence, prefix,
            #[cfg(feature = "dev-log")] number: _number,
            clock, _lease: lease, owner: self.clone(), stop_sensitive })
        })
    }
    fn report_result(&self, result: io::Result<()>) -> io::Result<()> {
        result.map_err(|error| {
            if self.0.cancel.load(Ordering::Acquire) { return error; }
            repair::video_error(self.failure(error))
        })
    }

    fn run_history(&self, policy: &FramePolicy, mut transitions: super::pipeline::channel::Receiver<Epoch>,
        video: super::pipeline::channel::Sender<RepairUpdate>) -> io::Result<()> {
        #[cfg(feature = "dev-log")]
        let _diagnostics = super::video_diagnostics::OwnerSession::start();
        let mut epochs = Epochs::default();
        let mut history = cache::History::default();
        let mut observed = None;
        let send = |update| {
            video.send(update);
            if let Some(png) = self.0.png_updates.get() { png.send(update); }
        };
        loop {
            self.0.history_wake.take();
            if self.0.cancel.load(Ordering::Acquire) || self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).closed {
                #[cfg(feature = "dev-log")]
                history.report_operations(epochs.revision);
                return Ok(());
            }
            for _ in 0..super::pipeline::channel::CAPACITY {
                let Ok(next) = transitions.try_recv() else { break; };
                if let Some(entry) = epochs.apply(next)? { send(RepairUpdate::Epoch(entry)); }
            }
            let revision = policy.repair_revision();
            if epochs.revision != 0 && observed != Some(revision) {
                if let Some(change) = history.advance(&self.snapshot(false)?, &epochs)? {
                    send(RepairUpdate::History(change));
                }
                observed = Some(revision);
            }
            self.0.history_wake.wait(None);
        }
    }

    fn run(&self, policy: &FramePolicy, mut updates: super::pipeline::channel::Receiver<RepairUpdate>) -> io::Result<()> {
    #[cfg(feature = "dev-log")]
    let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
        let _apartment = super::com_apartment().map_err(repair::video_error)?;
        let _runtime = super::mf::Runtime::initialize().map_err(repair::video_error)?;
        const CLEANUP_PERIOD: Duration = Duration::from_secs(60);
        let mut cleanup_at = Instant::now() + CLEANUP_PERIOD;
        let mut processed = None;
        let mut epochs = Epochs::default();
        let mut bundle_progress = bundles::Progress::default();
        let mut waiting = WaitFor::default();
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            // Clear before reading state. Native work may consume park tokens,
            // but a publication during it must remain latched until the next read.
            self.0.wake.take();
            if self.0.cancel.load(Ordering::Acquire) { return Err(technical_error(io::ErrorKind::Other, "Live correction cancelled")); }
            for _ in 0..super::pipeline::channel::CAPACITY {
                let Ok(update) = updates.try_recv() else { break; };
                epochs.receive(update);
            }
            let observation = self.observe(policy)?;
            if Instant::now() >= cleanup_at {
                if let Some(now) = observation.time {
                    let cutoff = SessionTimeUs(now.0.saturating_sub(CLEANUP_PERIOD.as_micros() as i64));
                    self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).withdrawals.expire(cutoff);
                }
                cleanup_at = Instant::now() + CLEANUP_PERIOD;
            }
            let generation = epochs.revision;
            let closing = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).closed;
            // The final owner re-evaluates the closed, current journals including
            // all accepted tail evidence. A job that missed the handoff cannot
            // have removed any still-referenced media.
            if closing { return Ok(()); }
            if self.applying() {
                self.check()?;
                self.0.wake.wait(self.0.worker.media_repair_wait_deadline().into_iter().chain(Some(cleanup_at)).min());
                continue;
            }
            let revision = (generation, observation.revisions);
            if waiting.pending() { self.check()?; }
            if observation.time.is_some() && (bundle_progress.ready(self, &epochs) || waiting.reached(observation.time)
                || generation != 0 && processed != Some(revision)) {
                let snapshot = self.snapshot(false)?;
                waiting = crate::platform::windows::trace_result!(BundleCorrection, [0, generation, snapshot.number], {
                    bundles::process(self, &snapshot, &mut bundle_progress, &mut epochs)
                })?;
                #[cfg(feature = "dev-log")]
                super::video_diagnostics::observe_wait(waiting, [0, generation, snapshot.number]);
                processed = Some(revision);
                if bundle_progress.ready(self, &epochs) { continue; }
            }
            let deadline = self.deadline(waiting)?.into_iter()
                .chain(self.0.worker.media_repair_wait_deadline().filter(|_| waiting.pending())).chain(Some(cleanup_at)).min();
            {
                #[cfg(feature = "dev-log")]
                let _park = super::video_diagnostics::owner_span(super::video_diagnostics::Stage::RepairPark, [0; 3]);
                self.0.wake.wait(deadline);
            }
        }
    }
}
struct Snapshot { fence: SessionTimeUs, prefix: Provisional<Raw>,
    #[cfg(feature = "dev-log")] number: u64,
    clock: ClockOrigin,
    _lease: super::controller::MediaRepairLease, owner: Handle, stop_sensitive: bool }
impl Snapshot {
    fn check(&self) -> io::Result<()> { self.owner.check_snapshot(self.stop_sensitive) }
}
pub(super) use images::Withdrawals;
fn invalid() -> io::Error { technical_error(io::ErrorKind::Other, "Inconsistent live correction ownership or provenance") }
#[cfg(test)]
pub(super) mod tests;
