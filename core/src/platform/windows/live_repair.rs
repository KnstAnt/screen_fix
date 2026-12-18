//! History/metadata owns the native evidence cursor and lifecycle transitions.
//! Video and PNG receive independent bounded updates and correct their own media.
//! Final publication belongs to the package owner after both workers have joined.
use crate::package::diagnostics::cause::technical_error;

mod bundles;
mod images;
pub(super) use images::RevokedImages;
mod cache;
pub(super) use images::Progress as ImageProgress;
pub(super) use bundles::Prepared;

use std::{fs, io, path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};
#[cfg(any(test, feature = "dev-log"))]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::{sync::{Mutex, PoisonError}, thread};
use serde::{Deserialize, Serialize};
use crate::{package::{metadata::{MonitorVideo, SelectedSourceKind},
    revocation::{domains::Domain, journal::{Recorder, Provisional}, raw::Raw}},
    protocol::{AdmissionEpoch, ClockOrigin, SessionTimeUs, StreamId}};
#[cfg(test)]
use crate::{package::revocation::timeline::Span, session::AdmissionBoundary};
use super::{controller::WorkerSession, repair, video::Withdrawal};

pub(super) const REVOCATION_WINDOW: Duration = Duration::from_secs(60);
pub(super) const CLEANUP_INTERVAL: Duration = Duration::from_secs(10);

pub(super) fn cleanup_before(now: SessionTimeUs) -> SessionTimeUs {
    SessionTimeUs(now.0.saturating_sub(REVOCATION_WINDOW.as_micros() as i64))
}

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
pub(super) enum ImageCorrection { Complete, Pending(WaitFor), Stopped }

#[derive(Clone)]
pub(super) struct Handle(Arc<Shared>);
#[cfg(test)]
struct Registration {
    #[cfg(test)]
    closed: bool,
    #[cfg(test)] fixture_failed: bool,
    #[cfg(test)] fixture_epochs: Epochs,
    #[cfg(test)] frames: Option<crate::package::journal::ReadablePrefix>,
    #[cfg(test)] frames_version: u64,
}
#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
struct Epochs {
    readable: Option<crate::package::journal::ReadablePrefix>,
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
                cache::Changes::registration(entry.updated, entry.value.epoch)
            }
            RepairUpdate::History(change, prefix) => {
                if self.readable.is_none_or(|old| old.rows < prefix.rows) { self.readable = Some(prefix); }
                change
            }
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
    #[cfg(test)] registration: Mutex<Registration>,
    mp4_updates: std::sync::OnceLock<super::pipeline::channel::Sender<BundleUpdate>>,
    png_updates: std::sync::OnceLock<super::pipeline::channel::Sender<RepairUpdate>>,
    mp4_withdrawals: std::sync::OnceLock<super::pipeline::channel::Sender<Withdrawal>>,
    png_withdrawals: std::sync::OnceLock<super::pipeline::channel::Sender<Withdrawal>>,
    install: super::pipeline::channel::Sender<Prepared>,
    frames_commands: super::pipeline::channel::Sender<super::video::JournalCommand>,
    #[cfg(test)] fixture_withdrawal_time: std::sync::OnceLock<SessionTimeUs>,
    #[cfg(test)] fixture_frames: Mutex<Option<crate::package::journal::JournalFile>>,
    wake: Arc<super::pipeline::Wake>,
    #[cfg(any(test, feature = "dev-log"))]
    snapshot_number: std::sync::atomic::AtomicU64,
}
#[derive(Clone, Copy)]
enum RepairUpdate {
    Epoch(RegisteredEpoch),
    History(cache::Changes, crate::package::journal::ReadablePrefix),
}

enum BundleUpdate {
    Published(crate::package::metadata::SegmentSummary),
    Installed { monitor: crate::protocol::MonitorId, obsolete: crate::protocol::SegmentId,
        replacements: Vec<crate::package::metadata::SegmentSummary>,
        version: u64, prefix: crate::package::journal::ReadablePrefix },
    Prefix { version: u64, prefix: crate::package::journal::ReadablePrefix },
    PublishedWithdrawal { id: crate::protocol::FrameId, captured: SessionTimeUs, through: u64 },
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
    live_result: std::sync::mpsc::Receiver<io::Result<Withdrawals>>,
    closed_jobs: Option<std::sync::mpsc::SyncSender<repair::ClosedSegment>>,
    history: Option<std::sync::mpsc::Receiver<io::Result<()>>>,
}
impl Owner {
    pub fn start(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>,
        install: super::pipeline::channel::Sender<Prepared>, frames_commands: super::pipeline::channel::Sender<super::video::JournalCommand>) -> io::Result<Self> {
        let handle = Handle::create(root, worker, evidence, install, frames_commands)?;
        let (epochs, transitions) = super::pipeline::channel::channel(handle.0.evidence.wake.clone());
        let (video, updates) = super::pipeline::channel::channel(handle.0.wake.clone());
        // A published withdrawal follows its Frames prefix. A direct capture
        // withdrawal has its own age limit and needs no inventory or epoch.
        let (history, changes) = super::pipeline::channel::channel(handle.0.wake.clone());
        let (direct, withdrawals) = super::pipeline::channel::channel(handle.0.wake.clone());
        #[cfg(feature = "dev-log")]
        {
            video.classify(&["Published", "Installed", "Prefix", "PublishedWithdrawal"], |update| match update {
                BundleUpdate::Published(_) => 0,
                BundleUpdate::Installed { .. } => 1,
                BundleUpdate::Prefix { .. } => 2,
                BundleUpdate::PublishedWithdrawal { .. } => 3,
            });
            history.classify(&["Epoch", "History"], |update| match update {
                RepairUpdate::Epoch(_) => 0,
                RepairUpdate::History(..) => 1,
            });
            direct.classify(&["Withdrawal"], |_| 0);
        }
        handle.0.mp4_withdrawals.set(direct).map_err(|_| invalid())?;
        handle.0.mp4_updates.set(video).map_err(|_| invalid())?;
        let target = handle.clone();
        let (live_done, live_result) = std::sync::mpsc::sync_channel(1);
        let (closed_jobs, jobs) = std::sync::mpsc::sync_channel::<repair::ClosedSegment>(1);
        worker.start_package_owner("live-media-repair", crate::package::diagnostics::FailureComponent::Video, move || {
            target.0.worker.bind_correction_input(super::controller::CorrectionOwner::Video);
            target.0.wake.bind();
            target.0.worker.pipeline_notify().connect_repair(&target.0.wake);
            let session = (|| -> io::Result<_> {
                let apartment = super::com_apartment().map_err(repair::video_error)?;
                let runtime = super::mf::Runtime::initialize().map_err(repair::video_error)?;
                Ok((runtime, apartment))
            })();
            let _codec = match session {
                Ok(codec) => codec,
                Err(error) => {
                    let _ = live_done.send(target.report_result(Err(error)));
                    return;
                }
            };
            let result = target.run(updates, changes, withdrawals);
            let success = result.is_ok();
            if live_done.send(target.report_result(result)).is_ok() && success {
                while let Ok(job) = jobs.recv() { job.execute(&target.0.worker); }
            }
        })?;
        let mut owner = Self { handle, epochs, history: None, live_result, closed_jobs: Some(closed_jobs) };
        owner.history = Some(owner.handle.attach_history(transitions, history)
            .inspect_err(|_| owner.close_inputs())?);
        Ok(owner)
    }

    fn close_inputs(&self) {
        self.epochs.close();
        // Both senders are installed before launching the correction owner.
        if let Some(withdrawals) = self.handle.0.mp4_withdrawals.get() { withdrawals.close(); }
        if let Some(updates) = self.handle.0.mp4_updates.get() { updates.close(); }
    }

    pub fn handle(&self) -> Handle { self.handle.clone() }
    /// Call after capture, video, PNG and their journals have joined. The
    /// package owner has entered post-capture repair before waiting here.
    pub fn finish_live(&mut self, video: &mut [MonitorVideo]) -> io::Result<Withdrawals> {
        #[cfg(test)]
        {
            let mut registry = self.handle.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
            registry.closed = true;
        }
        self.close_inputs();
        let history = self.history.take().ok_or_else(invalid)?.recv().map_err(|_| invalid()).and_then(|result| result);
        let video_result = self.live_result.recv().map_err(|_| invalid()).and_then(|result| result);
        let withdrawals = history.and(video_result)?;
        for monitor in video {
            monitor.repaired_samples = Some(monitor.segments.iter().try_fold(0_u64, |sum, segment|
                sum.checked_add(segment.frame_count).ok_or_else(invalid))?);
        }
        // Closed repair reads the canonical package and the transferred withdrawal ranges.
        fs::remove_dir_all(&self.handle.0.root)?;
        Ok(withdrawals)
    }
    pub fn closed_segment(&self, job: repair::ClosedSegment) -> io::Result<()> {
        self.closed_jobs.as_ref().ok_or_else(invalid)?.send(job).map_err(|_| invalid())
    }

    pub fn close_jobs(&mut self) {
        // Each closed segment has already returned its mapping or an error.
        drop(self.closed_jobs.take());
    }

    #[cfg(test)]
    pub fn finish(&mut self, video: &mut [MonitorVideo]) -> io::Result<Withdrawals> {
        let result = self.finish_live(video);
        self.close_jobs();
        result
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        drop(self.closed_jobs.take());
        if self.history.is_some() {
            // Make the same cancellation visible inside the reused codec
            // scheduler, not just between bundle operations.
            let error = super::unavailable("Live correction ownership ended before final handoff")
                .to_error(crate::package::diagnostics::FailureComponent::Video);
            if self.handle.0.worker.started() && !self.handle.0.worker.attempt_failed() {
                self.handle.0.worker.report_fault(crate::session::fault::FaultReport::attempt(&error));
            }
            self.close_inputs();
            if let Some(history) = self.history.take() { let _ = history.recv(); }
            let _ = self.live_result.recv();
        }
    }
}
impl Handle {
    #[cfg(test)]
    pub fn fixture_create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>) -> io::Result<Self> {
        Self::create(root, worker, evidence, super::pipeline::channel::channel(Default::default()).0, super::pipeline::channel::channel(Default::default()).0)
    }
    fn create(root: &Path, worker: &WorkerSession, evidence: Recorder<Raw>, install: super::pipeline::channel::Sender<Prepared>, frames_commands: super::pipeline::channel::Sender<super::video::JournalCommand>) -> io::Result<Self> {
        let directory = root.join("live_repair");
        fs::create_dir(&directory)?;
        Ok(Handle(Arc::new(Shared { root: directory, worker: worker.clone(), evidence, install, frames_commands,
            #[cfg(test)] registration: Mutex::new(Registration { #[cfg(test)] fixture_epochs: Default::default(), #[cfg(test)] closed: false, #[cfg(test)] fixture_failed: false, #[cfg(test)] frames: None, #[cfg(test)] frames_version: 0 }),
            png_updates: Default::default(), mp4_updates: Default::default(),
            png_withdrawals: Default::default(), mp4_withdrawals: Default::default(),
            #[cfg(test)] fixture_withdrawal_time: Default::default(),
            #[cfg(test)] fixture_frames: Mutex::new(None),
            wake: Arc::new(super::pipeline::Wake::default()),
            #[cfg(any(test, feature = "dev-log"))]
            snapshot_number: std::sync::atomic::AtomicU64::new(0) })))
    }

    fn submit(&self, job: Prepared) -> io::Result<()> {
        match self.0.install.send_counted(job, |_| ()) {
            super::pipeline::channel::Delivery::Queued | super::pipeline::channel::Delivery::Evicted(()) => Ok(()),
            super::pipeline::channel::Delivery::Closed if self.0.worker.stop_requested() => Ok(()),
            _ => Err(technical_error(io::ErrorKind::BrokenPipe, "The prepared Frames correction was not delivered")),
        }
    }

    pub fn wake(&self) { self.0.wake.publish(); }
    fn check(&self) -> io::Result<()> {
        self.0.worker.check_media_repair()
    }
    fn check_snapshot(&self, stop_sensitive: bool, worker: &WorkerSession) -> io::Result<()> {
        self.check_operation(stop_sensitive, worker)?;
        if self.0.evidence.failed() { return Err(invalid()); }
        Ok(())
    }

    fn check_operation(&self, stop_sensitive: bool, worker: &WorkerSession) -> io::Result<()> {
        if stop_sensitive && self.0.worker.stop_requested() {
            return Err(technical_error(io::ErrorKind::Interrupted, "Transfer PNG correction to the final owner"));
        }
        worker.check_media_repair()
    }
    #[cfg(test)]
    pub fn fixture_registration_revision(&self) -> u64 {
        self.0.registration.lock().unwrap_or_else(PoisonError::into_inner).fixture_epochs.revision
    }
    #[cfg(test)]
    pub fn attempt_origin(&self) -> Option<ClockOrigin> { self.0.worker.attempt_origin() }
    pub(in crate::platform::windows) fn observation_at(origin: Option<ClockOrigin>) -> io::Result<Option<SessionTimeUs>> {
        origin.map(|clock|
            clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())).transpose()
    }
    pub fn check_wait(&self) -> io::Result<()> { self.check() }
    #[cfg(test)]
    pub fn deadline(&self, wait: WaitFor) -> io::Result<Option<Instant>> {
        if wait.fence.is_none() { return Ok(None); }
        Self::deadline_from(wait, self.attempt_origin())
    }
    pub(in crate::platform::windows) fn deadline_from(wait: WaitFor, origin: Option<ClockOrigin>) -> io::Result<Option<Instant>> {
        let Some(required) = wait.fence else { return Ok(None); };
        let clock = origin.ok_or_else(invalid)?;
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
                    cache::Changes::include(&mut registry.fixture_epochs.changes, cache::Changes::registration(entry.updated, entry.value.epoch));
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
    #[cfg(test)]
    fn snapshot(&self, stop_sensitive: bool) -> io::Result<Snapshot> {
        self.snapshot_from(stop_sensitive, self.attempt_origin(), None)
    }

    fn snapshot_from(&self, stop_sensitive: bool, origin: Option<ClockOrigin>, published: Option<crate::package::journal::ReadablePrefix>) -> io::Result<Snapshot> {
        let owner = if stop_sensitive { super::controller::CorrectionOwner::Png } else { super::controller::CorrectionOwner::Video };
        let worker = self.0.worker.start_correction(owner)?;
        self.read_snapshot(stop_sensitive, &worker, origin, || match published {
            Some(prefix) => self.0.evidence.written_prefix(prefix),
            None => self.read_prefix(stop_sensitive, &worker, None),
        })
    }

    fn read_prefix(&self, stop_sensitive: bool, worker: &WorkerSession, published: Option<crate::package::journal::ReadablePrefix>) -> io::Result<Provisional<Raw>> {
        let wake = if stop_sensitive {
            self.0.png_updates.get().ok_or_else(invalid)?.receiver_wake()
        } else {
            &self.0.wake
        };
        // Inline fixtures run the owner's pass without its thread entry point.
        #[cfg(test)]
        wake.bind();
        self.0.evidence.live_snapshot(published, wake,
            || self.check_operation(stop_sensitive, worker),
            || worker.media_repair_wait_deadline())
    }

    fn read_snapshot(&self, stop_sensitive: bool, worker: &WorkerSession, origin: Option<ClockOrigin>, prefix: impl FnOnce() -> io::Result<Provisional<Raw>>) -> io::Result<Snapshot> {
        crate::platform::windows::trace_result!(HistorySnapshot, [0; 3], {
        self.check_snapshot(stop_sensitive, worker)?;
        #[cfg(any(test, feature = "dev-log"))]
        let _number = self.0.snapshot_number.fetch_add(1, Ordering::Relaxed);
        let clock = origin.ok_or_else(invalid)?;
        let prefix = prefix()?;
        worker.check_media_repair()?;
        let fence = clock.time(super::clock::qpc().map_err(repair::video_error)?).map_err(|_| invalid())?;
        Ok(Snapshot { fence, prefix,
            #[cfg(feature = "dev-log")] number: _number,
            clock, worker: worker.clone(), owner: self.clone(), stop_sensitive })
        })
    }
    fn report_result<T>(&self, result: io::Result<T>) -> io::Result<T> {
        result.map_err(|error| {
            if self.0.worker.attempt_failed() { return error; }
            repair::video_error(self.failure(error))
        })
    }

    fn attach_history(&self, mut transitions: super::pipeline::channel::Receiver<Epoch>,
        video: super::pipeline::channel::Sender<RepairUpdate>) -> io::Result<std::sync::mpsc::Receiver<io::Result<()>>> {
        let target = self.clone();
        let mut epochs = Epochs::default();
        let mut history = cache::History::default();
        let mut history_origin = None;
        let mut observed = None;
        let (done, completion) = std::sync::mpsc::sync_channel(1);
        self.0.evidence.service_history(Box::new(move |file| {
            // Standalone fixtures may run the evidence journal outside Merge.
            #[cfg(test)]
            target.0.worker.bind_correction_input(super::controller::CorrectionOwner::History);
            let step = (|| -> io::Result<bool> {
                if transitions.is_closed() || target.0.worker.attempt_failed() {
                    #[cfg(feature = "dev-log")]
                    history.report_operations(epochs.revision);
                    return Ok(false);
                }
                let send = |update| {
                    video.send(update);
                    if let Some(png) = target.0.png_updates.get() { png.send(update); }
                };
                for _ in 0..super::pipeline::channel::CAPACITY {
                    let Ok(next) = transitions.try_recv() else { break; };
                    if let Some(entry) = epochs.apply(next)? { send(RepairUpdate::Epoch(entry)); }
                }
                let rows = file.written_rows();
                if epochs.revision != 0 && observed != Some(rows) {
                    let worker = target.0.worker.start_correction(super::controller::CorrectionOwner::History)?;
                    let origin = worker.correction_origin(&mut history_origin);
                    let snapshot = target.read_snapshot(false, &worker, origin, || {
                        target.0.evidence.written_prefix(file.readable_prefix().map_err(io::Error::other)?)
                    })?;
                    if let Some(change) = history.advance(&snapshot, &epochs)? { send(RepairUpdate::History(change, snapshot.prefix.readable_prefix())); }
                    observed = Some(rows);
                }
                Ok(true)
            })();
            if matches!(step, Ok(true)) { return true; }
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("fifo", "history_epochs={:?}", transitions.counts());
            let _ = done.try_send(target.report_result(step.map(|_| ())));
            false
        }))?;
        Ok(completion)
    }

    fn run(&self,
        mut updates: super::pipeline::channel::Receiver<BundleUpdate>,
        mut changes: super::pipeline::channel::Receiver<RepairUpdate>,
        mut withdrawals: super::pipeline::channel::Receiver<Withdrawal>) -> io::Result<Withdrawals> {
    #[cfg(feature = "dev-log")]
    let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
        let mut cleanup_at = Instant::now() + CLEANUP_INTERVAL;
        let mut epochs = Epochs::default();
        let mut bundle_progress = bundles::Progress::default();
        let mut waiting = WaitFor::default();
        let mut video_origin = None;
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            // Clear before reading state. Native work may consume park tokens,
            // but a publication during it must remain latched until the next read.
            self.0.wake.take();
            if self.0.worker.attempt_failed() { return Err(technical_error(io::ErrorKind::Other, "Live correction cancelled")); }
            for _ in 0..super::pipeline::channel::CAPACITY {
                let Ok(update) = withdrawals.try_recv() else { break; };
                bundle_progress.receive_withdrawal(update.id, update.captured);
            }
            for _ in 0..super::pipeline::channel::CAPACITY {
                let Ok(update) = changes.try_recv() else { break; };
                epochs.receive(update);
            }
            for _ in 0..super::pipeline::channel::CAPACITY {
                let Ok(update) = updates.try_recv() else { break; };
                bundle_progress.receive(update);
            }
            let origin = self.0.worker.correction_origin(&mut video_origin);
            if Instant::now() >= cleanup_at {
                if let Some(now) = Self::observation_at(origin)? {
                    let cutoff = cleanup_before(now);
                    bundle_progress.expire(cutoff);
                }
                cleanup_at = Instant::now() + CLEANUP_INTERVAL;
            }
            #[cfg(feature = "dev-log")]
            let generation = epochs.revision;
            let closing = updates.is_closed();
            // The final owner re-evaluates the closed, current journals including
            // all accepted tail evidence. A job that missed the handoff cannot
            // have removed any still-referenced media.
            if closing {
                // Capture, encoders and PNG have joined. Drain the accepted tail
                // after close so a concurrent last publication is included.
                while let Ok(update) = withdrawals.try_recv() {
                    bundle_progress.receive_withdrawal(update.id, update.captured);
                }
                while let Ok(update) = updates.try_recv() {
                    bundle_progress.receive(update);
                }
                #[cfg(feature = "dev-log")]
                crate::devlog::batch(|batch| {
                    crate::devlog::devlog!(batch; "fifo", "mp4_updates={:?}", updates.counts());
                    crate::devlog::devlog!(batch; "fifo", "mp4_history={:?} mp4_withdrawals={:?}", changes.counts(), withdrawals.counts());
                    for op in withdrawals.operation_counts() { crate::devlog::devlog!(batch; "fifo", "mp4_withdrawals={op:?}"); }
                    for op in changes.operation_counts() { crate::devlog::devlog!(batch; "fifo", "mp4_history={op:?}"); }
                    for op in updates.operation_counts() { crate::devlog::devlog!(batch; "fifo", "mp4_updates={op:?}"); }
                });
                let pending = bundle_progress.installation_pending(self)?;
                return Ok(bundle_progress.finish(pending));
            }
            if bundle_progress.installation_pending(self)? {
                self.check()?;
                self.0.wake.wait(self.0.worker.media_repair_wait_deadline().into_iter()
                    .chain(bundle_progress.installation_deadline()).chain(Some(cleanup_at)).min());
                continue;
            }
            if waiting.pending() { self.check()?; }
            // History supplies the affected ranges together with their readable
            // prefix. A raw observation alone does not invalidate media.
            let ready = bundle_progress.needs_service(&epochs);
            let origin = if ready || waiting.fence.is_some() { origin } else { None };
            if origin.is_some() && (ready || waiting.reached(Self::observation_at(origin)?)) {
                let snapshot = self.snapshot_from(false, origin, epochs.readable)?;
                waiting = crate::platform::windows::trace_result!(BundleCorrection, [0, generation, snapshot.number], {
                    bundles::process(self, &snapshot, &mut bundle_progress, &mut epochs)
                })?;
                #[cfg(feature = "dev-log")]
                super::video_diagnostics::observe_wait(waiting, [0, generation, snapshot.number]);
                if bundle_progress.needs_service(&epochs) { continue; }
            }
            let deadline = Self::deadline_from(waiting, origin)?.into_iter()
                .chain(waiting.pending().then(|| self.0.worker.media_repair_wait_deadline()).flatten()).chain(Some(cleanup_at)).min();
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
    worker: WorkerSession, owner: Handle, stop_sensitive: bool }
impl Snapshot {
    fn refresh(&self) -> io::Result<Snapshot> {
        self.owner.read_snapshot(self.stop_sensitive, &self.worker, Some(self.clock), || self.owner.read_prefix(self.stop_sensitive, &self.worker, Some(self.prefix.readable_prefix())))
    }

    fn check(&self) -> io::Result<()> { self.owner.check_snapshot(self.stop_sensitive, &self.worker) }
}
pub(super) use images::Withdrawals;
fn invalid() -> io::Error { technical_error(io::ErrorKind::Other, "Inconsistent live correction ownership or provenance") }
#[cfg(test)]
pub(super) mod tests;
