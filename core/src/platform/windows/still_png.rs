//! The attempt's sole native PNG encoder and image publisher.

use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    time::{Duration, Instant},
};

use crate::{
    capture::frame::CaptureColor,
    package::{
        ArtifactKind, ArtifactRef, ImageDigest, raw_relative,
        diagnostics::{Failure, FailureComponent},
        journal::{JournalIngress, ReadablePrefix},
        metadata::{AttemptLayout, ImageFile, LostActivity, PngCounters},
        outcome::HealthKind,
    },
    protocol::MonitorId,
    platform::windows::controller::WorkerSession,
    session::fault::FaultReport,
};

use super::{ProbeError, clock, pipeline::channel, readback::Pixels, still_rows::{Rows, StillCoverage, StillJournal}};


const MAX_NEW_IMAGES: usize = 6;
pub(super) const PROGRESS_WAIT: Duration = Duration::from_secs(15);
const WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Priority {
    Idle,
    Final,
    Start,
    Checkpoint,
    Settled,
    Next,
    BeforeSeen,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Dropped {
    Capacity,
    LowerPriority,
    WorkerClosed,
    Deadline,
    ApprovalSuppressed,
    /// The PNG encoder stopped for the rest of the attempt (§6.2 row 16).
    PngWorkerUnavailable,
}

#[derive(Debug)]
pub(super) enum Outcome {
    Saved { reference: ArtifactRef, reused: bool, capture_revision: Option<u64> },
    Dropped(Dropped),
    Failed { operation: &'static str, native_code: Option<i32> },
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct JobTrace { attempts: u64, rate_pending: u64, processing_us: u128 }

enum Command {
    Job(Job),
    Promote { id: u64, policy: Policy },
}

impl Command {
    fn evicted(&self, queue: &Queue) {
        if let Self::Job(job) = self {
            queue.transport_evicted.fetch_add(1, Ordering::Relaxed);
            let _ = job.reply.try_send(Outcome::Dropped(Dropped::Capacity));
        }
    }
}

struct Job {
    id: u64,
    #[cfg(feature = "dev-log")]
    trace: JobTrace,
    offered_at: Instant,
    pixels: Arc<Pixels>,
    policy: Policy,
    not_before: Instant,
    digest: Option<ImageDigest>,
    reply: SyncSender<Outcome>,
    /// Set when the requesting slot gave up the job; checked before the image
    /// is written and before it is published.
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Policy {
    coverage: Option<StillCoverage>,
    priority: Priority,
    exempt: bool,
}

struct Queue {
    writes: OnceLock<channel::Sender<Instant>>,
    wake: Arc<super::pipeline::Wake>,
    notifications: OnceLock<super::pipeline::Notify>,
    offered: AtomicU64,
    transport_evicted: AtomicU64,
    transport_closed: AtomicU64,
    buffer_evicted: AtomicU64,
    buffer_closed: AtomicU64,
}

impl Job {
    fn unless_cancelled(self, queue: &Queue) -> Option<Self> {
        if !self.cancelled.load(Ordering::Acquire) { return Some(self); }
        let _ = self.reply.try_send(Outcome::Dropped(Dropped::Deadline));
        drop(self);
        queue.completed();
        None
    }
}

impl Default for Queue {
    fn default() -> Self {
        Self { writes: OnceLock::new(),
            wake: Arc::new(super::pipeline::Wake::default()), notifications: OnceLock::new(), offered: AtomicU64::new(0), transport_evicted: AtomicU64::new(0), transport_closed: AtomicU64::new(0), buffer_evicted: AtomicU64::new(0), buffer_closed: AtomicU64::new(0) }
    }
}

impl Queue {
    fn completed(&self) {
        if let Some(notify) = self.notifications.get() { notify.publish(super::pipeline::Event::Png); }
    }
}

pub(super) type FinishResult = Result<Option<super::mp4::SegmentToVerify>, ProbeError>;
type FinishRequest = (super::mp4::FinishJob, channel::Sender<FinishResult>);

#[derive(Clone)]
pub(super) struct Inbox(Arc<Queue>, Arc<channel::Sender<Command>>, channel::Sender<FinishRequest>);

impl Inbox {
    pub fn finish_segment(&self, job: super::mp4::FinishJob, wake: Arc<channel::Wake>) -> channel::Receiver<FinishResult> {
        let (reply, receive) = channel::channel_with_capacity(wake, 1);
        self.2.send((job, reply));
        receive
    }

    pub fn connect_writes(&self, sender: channel::Sender<Instant>) {
        let _ = self.0.writes.set(sender);
    }

    #[cfg(test)]
    pub fn request(&self, pixels: impl Into<Arc<Pixels>>, priority: Priority, exempt: bool, coverage: Option<StillCoverage>) -> Result<Ticket, Dropped> {
        self.request_selected(pixels.into(), priority, exempt, coverage, None)
    }

    pub fn request_selected(&self, pixels: Arc<Pixels>, priority: Priority, exempt: bool,
        coverage: Option<StillCoverage>, downloads: Option<&super::readback::Downloads>,
    ) -> Result<Ticket, Dropped> {
        let offered_at = Instant::now();
        let id = self.0.offered.fetch_add(1, Ordering::Relaxed);
        let (reply, result) = sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let policy = Policy { coverage, priority, exempt };
        let job = Job {
            id: id,
            #[cfg(feature = "dev-log")] trace: JobTrace::default(),
            offered_at, pixels, policy, not_before: offered_at,
            digest: None, reply, cancelled: Arc::clone(&cancelled) };
        if let Some(downloads) = downloads {
            let selected = SelectedPng { inbox: self.clone(), job: Some(job), evicted: std::cell::Cell::new(false) };
            if matches!(downloads.send_counted(super::readback::DownloadJob::Selected(selected), super::readback::DownloadJob::evicted), channel::Delivery::Closed) {
                return Err(Dropped::WorkerClosed);
            }
        } else {
            self.enqueue(job)?;
        }
        Ok(Ticket { result, cancelled, id, ingress: Arc::downgrade(&self.1), downloads: downloads.cloned(), queue: Arc::downgrade(&self.0) })
    }
    fn enqueue(&self, job: Job) -> Result<bool, Dropped> {
        let Some(job) = job.unless_cancelled(&self.0) else { return Ok(false); };
        match self.1.send_counted(Command::Job(job), |lost| lost.evicted(&self.0)) {
            channel::Delivery::Closed => {
                self.0.transport_closed.fetch_add(1, Ordering::Relaxed);
                return Err(Dropped::WorkerClosed);
            }
            channel::Delivery::Evicted(()) => self.0.completed(),
            channel::Delivery::Queued => {}
        }
        self.0.completed();
        Ok(true)
    }

}

/// The CPU buffer worker forwards the existing job and ticket. Its entry
/// owns the pixels until PNG accepts them or the CPU FIFO evicts the entry.
pub(super) struct SelectedPng {
    inbox: Inbox,
    job: Option<Job>,
    pub evicted: std::cell::Cell<bool>,
}

impl SelectedPng {
    pub fn submit(mut self) -> bool {
        let job = self.job.take().expect("selected PNG job");
        self.inbox.enqueue(job).unwrap_or_else(|_| {
            self.inbox.0.completed();
            false
        })
    }
}

impl Drop for SelectedPng {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            let reason = if self.evicted.get() {
                self.inbox.0.buffer_evicted.fetch_add(1, Ordering::Relaxed);
                Dropped::Capacity
            } else {
                self.inbox.0.buffer_closed.fetch_add(1, Ordering::Relaxed);
                Dropped::WorkerClosed
            };
            let _ = job.reply.try_send(Outcome::Dropped(reason));
            self.inbox.0.completed();
        }
    }
}

pub(super) struct Promotion {
    queue: Weak<Queue>,
    ingress: Weak<channel::Sender<Command>>,
    id: u64,
    policy: Policy,
}

impl Promotion {
    pub fn submit(self) {
        if let (Some(ingress), Some(queue)) = (self.ingress.upgrade(), self.queue.upgrade()) {
            if matches!(ingress.send_counted(Command::Promote { id: self.id, policy: self.policy }, |lost| lost.evicted(&queue)), channel::Delivery::Evicted(())) {
                queue.completed();
            }
        }
    }
}

/// Dropping an unfinished ticket cancels its job.
pub(super) struct Ticket {
    result: Receiver<Outcome>,
    cancelled: Arc<AtomicBool>,
    id: u64,
    ingress: Weak<channel::Sender<Command>>,
    downloads: Option<super::readback::Downloads>,
    queue: Weak<Queue>,
}

impl Ticket {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(queue) = self.queue.upgrade() { queue.wake.publish(); }
    }

    pub fn promote(&self, priority: Priority, exempt: bool, coverage: Option<StillCoverage>) {
        let update = Promotion { queue: self.queue.clone(), ingress: self.ingress.clone(), id: self.id, policy: Policy { priority, exempt, coverage } };
        if let Some(downloads) = &self.downloads {
            downloads.send_counted(super::readback::DownloadJob::Promote(update), super::readback::DownloadJob::evicted);
        } else {
            update.submit();
        }
    }

    pub fn poll(&self) -> Option<Outcome> {
        match self.result.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Disconnected) => Some(Outcome::Dropped(Dropped::WorkerClosed)),
            Err(TryRecvError::Empty) => None,
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) { self.cancel(); }
}

/// The new images each monitor published within the last `WINDOW`.
#[derive(Default)]
struct RateWindow(HashMap<MonitorId, VecDeque<Instant>>);

impl RateWindow {
    /// Forget the images of `monitor` older than `WINDOW`; true while it may
    /// publish another new image.
    fn admits(&mut self, monitor: MonitorId) -> bool {
        let rate = self.0.entry(monitor).or_default();
        let now = Instant::now();
        while rate.front().is_some_and(|old| now.duration_since(*old) >= WINDOW) {
            rate.pop_front();
        }
        rate.len() < MAX_NEW_IMAGES
    }

    fn next_admission(&self, monitor: MonitorId) -> Option<Instant> {
        self.0.get(&monitor).and_then(|rate| rate.front()).map(|at| *at + WINDOW)
    }

    /// Count a new image of `monitor` published now.
    fn record(&mut self, monitor: MonitorId) {
        self.0.entry(monitor).or_default().push_back(Instant::now());
    }
}

pub(super) struct Worker {
    cursor: Option<super::context::cursor::Writer>,
    bans: Option<super::context::MediaBans>,
    live: Option<super::live_repair::Handle>,
    live_checked: Option<ReadablePrefix>,
    image_progress: super::live_repair::ImageProgress,
    live_wait: super::live_repair::WaitFor,
    withdrawal_cleanup: Instant,
    #[cfg(test)]
    fixture_gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>, super::pipeline::Notify)>,
    #[cfg(test)]
    fixture_iteration: Option<(SyncSender<(u64, bool)>, Receiver<()>)>,
    #[cfg(test)] fixture_synthetic_source_clock: bool,
    #[cfg(all(test, feature = "dev-log"))] fixture_measurement_phases: bool,
    input: Arc<Queue>,
    ingress: channel::Receiver<Command>,
    segments: channel::Receiver<FinishRequest>,
    jobs: VecDeque<Job>,
    capacity: usize,
    rejected: u64,
    evicted: u64,
    peak: usize,
    rows: StillJournal,
    boundaries: Option<super::pipeline::InputPrefix>,
    rate: RateWindow,
    /// The operation of the current PNG write failure episode, reported once.
    failing: Option<&'static str>,
    /// The encoder stopped after an unexpected exit; jobs are dropped (§6.2 row 16).
    encoder_lost: bool,
    /// Every image this worker published (M1-09 output inventory).
    images: Vec<ImageFile>,
    /// Append-only publication intent, durable before a digest can be exposed.
    /// Also covers successful files whose requesting slot loses its row.
    provenance: Option<File>,
    provenance_prefix: ReadablePrefix,

}

impl Worker {
    pub fn new(lanes: usize) -> (Inbox, Vec<Rows>, Self) {
        // Each monitor owns at most CPU_IMAGES readback/PNG buffers. The
        // current encode owns one of those buffers too.
        let input = Arc::new(Queue::default());
        let (send, ingress) = channel::channel(input.wake.clone());
        let (rows, journal) = StillJournal::new(lanes, input.wake.clone());
        let (finish, segments) = channel::channel_with_capacity(input.wake.clone(), lanes.max(1));
        (Inbox(Arc::clone(&input), Arc::new(send), finish), rows, Self {
            segments, cursor: None,
            ingress, jobs: VecDeque::new(), capacity: lanes.saturating_mul(super::readback::CPU_IMAGES),
            rejected: 0, evicted: 0, peak: 0,
            input, boundaries: None, rows: journal, rate: RateWindow::default(), failing: None, encoder_lost: false, images: Vec::new(), provenance: None, provenance_prefix: ReadablePrefix { rows: 0, bytes: 0 },
            bans: None, live: None, live_checked: None, image_progress: Default::default(), live_wait: super::live_repair::WaitFor::default(), withdrawal_cleanup: Instant::now() + super::live_repair::CLEANUP_PERIOD,
            #[cfg(test)] fixture_gate: None,
            #[cfg(test)] fixture_iteration: None,
            #[cfg(test)] fixture_synthetic_source_clock: false,
            #[cfg(all(test, feature = "dev-log"))] fixture_measurement_phases: false,
        })
    }

    pub fn connect_boundaries(&mut self, notify: &super::pipeline::Notify) -> Result<(), ProbeError> {
        self.boundaries = Some(notify.connect_still_boundaries()
            .ok_or_else(|| super::unavailable("Connect Stills to recording boundaries"))?);
        Ok(())
    }

    /// Admit a finite FIFO batch before selecting jobs or performing disk work.
    pub(super) fn receive_jobs(&mut self) {
        for _ in 0..channel::CAPACITY {
            let job = match self.ingress.try_recv() {
                Ok(Command::Job(job)) => job,
                Ok(Command::Promote { id, policy }) => {
                    if let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) {
                        job.policy.priority = job.policy.priority.max(policy.priority);
                        job.policy.exempt |= policy.exempt;
                        job.policy.coverage = policy.coverage;
                    }
                    continue;
                }
                Err(_) => break,
            };
            let Some(job) = job.unless_cancelled(&self.input) else { continue; };
            if self.jobs.len() >= self.capacity {
                let priority = job.policy.priority;
                let victim = self.jobs.iter().enumerate().rev().map(|(index, queued)| {
                    (index, queued.policy.priority)
                }).min_by_key(|(_, value)| *value).filter(|(_, value)| *value < priority);
                if let Some((index, _)) = victim {
                    let lost = self.jobs.remove(index).expect("selected queued PNG");
                    self.evicted += 1;
                    let _ = lost.reply.try_send(Outcome::Dropped(Dropped::LowerPriority));
                } else {
                    self.rejected += 1;
                    let _ = job.reply.try_send(Outcome::Dropped(Dropped::Capacity));
                    self.input.completed();
                    continue;
                }
                self.input.completed();
            }
            self.jobs.push_back(job);
            self.peak = self.peak.max(self.jobs.len());
        }
    }

    pub fn attach_live(&mut self, policy: &super::context::FramePolicy) -> Result<(), ProbeError> {
        if let Some(live) = policy.live() { self.image_progress.connect(live, self.input.wake.clone()).map_err(|e| super::io_error("Connect PNG correction", e))?; }
        self.bans = Some(policy.connect_bans(self.input.wake.clone()));
        self.live = policy.live().cloned();
        Ok(())
    }

    fn session_time(&self, session: &WorkerSession) -> Option<crate::protocol::SessionTimeUs> {
        session.attempt_origin()?.time(clock::qpc().ok()?).ok()
    }

    fn correct_live_images(&mut self, session: &WorkerSession,
        mut reconcile: impl FnMut(&super::live_repair::Handle, super::live_repair::RevokedImages) -> io::Result<()>) -> Result<(), ProbeError> {
        crate::platform::windows::trace_result!(PngCorrection, [0; 3], {
        // Stop transfers correction to the package owner, while ordinary PNG
        // requests and journal rows drain under their original limits.
        if Instant::now() >= self.withdrawal_cleanup {
            if let Some(now) = self.session_time(session) { self.image_progress.expire(now); }
            self.withdrawal_cleanup = Instant::now() + super::live_repair::CLEANUP_PERIOD;
        }
        if session.stop_requested() {
            self.image_progress.receive_events();
            self.live_wait = Default::default();
            return Ok(());
        }
        if let Some(live) = &self.live {
            if self.live_wait.pending() { live.check_wait().map_err(|error| live.failure(error))?; }
            let observed = self.provenance_prefix;
            let ready = self.live_checked != Some(observed) || live.images_dirty(&self.image_progress);
            if !ready && self.live_wait.fence.is_none() { return Ok(()); }
            let Some(clock) = session.attempt_origin() else { return Ok(()); };
            if ready || self.live_wait.reached(super::live_repair::Handle::observation_at(Some(clock))
                .map_err(|error| live.failure(error))?) {
                self.live_wait = match crate::platform::windows::trace_result!(PngCorrectionActive, [0, 0, self.provenance_prefix.rows], {
                    live.correct_images(&mut self.image_progress, self.provenance_prefix, |revoked| reconcile(live, revoked))
                }).map_err(|error| live.failure(error))? {
                    super::live_repair::ImageCorrection::Complete => Default::default(),
                    super::live_repair::ImageCorrection::Pending(wait) => wait,
                    super::live_repair::ImageCorrection::Stopped => { self.live_wait = Default::default(); return Ok(()); },
                };
                // A later event remains dirty, even if it arrived during proof.
                self.live_checked = Some(observed);
            }
        }
        Ok(())
    
        })
    }

    #[cfg(test)]
    pub(super) fn fixture_iteration(&mut self, entered: SyncSender<(u64, bool)>, resume: Receiver<()>) {
        self.fixture_iteration = Some((entered, resume));
    }

    #[cfg(all(test, feature = "dev-log"))]
    pub(super) fn fixture_measurement_phases(&mut self) {
        self.fixture_measurement_phases = true;
        self.fixture_synthetic_source_clock = true;
    }

    #[cfg(test)]
    pub(super) fn fixture_gate(&mut self, entered: std::sync::mpsc::SyncSender<()>, release: std::sync::mpsc::Receiver<()>, notify: super::pipeline::Notify) {
        self.fixture_gate = Some((entered, release, notify));
    }

    pub fn connect_cursor(&mut self, wake: Arc<super::pipeline::Wake>) -> super::context::cursor::Port {
        let (writer, port) = super::context::cursor::Writer::connect(self.input.wake.clone(), wake);
        self.cursor = Some(writer);
        port
    }

    #[cfg(test)]
    pub fn run(self, layout: &AttemptLayout, journal: JournalIngress, session: &WorkerSession)
        -> super::PngResult
    {
        // Mirror the production PNG thread entry for standalone workers.
        session.bind_correction_input(super::controller::CorrectionOwner::Png);
        let output = self.run_with_disk(layout, journal, session, None).0;
        if let Err(error) = &output.2 { eprintln!("PNG fixture exited before join: {error}"); }
        output
    }

    pub fn run_with_disk(mut self, layout: &AttemptLayout, journal: JournalIngress, session: &WorkerSession,
        disk: Option<&mut super::controller::disk::Sampler>) -> (super::PngResult, Vec<ImageFile>) {
    #[cfg(feature = "dev-log")]
    let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
        let mut counters = PngCounters::default();
        let result = self.drain(layout, journal, session, &mut counters, disk);
        self.rows.report_transport();
        crate::devlog::devlog!("png", "segment_finalization={:?} drain_ok={}", self.segments.counts(), result.is_ok());
        self.image_progress.report_operations();
        self.close_image_counts(&mut counters);
        counters.jobs_offered = self.input.offered.load(Ordering::Relaxed);
        let closed = self.ingress.is_closed();
        let transport = self.ingress.counts();
        let lost_jobs = self.input.transport_evicted.load(Ordering::Relaxed);
        // Only after sender shutdown are all job eviction callbacks complete.
        let lost_promotions = if closed { transport.evicted.checked_sub(lost_jobs) } else { None };
        crate::devlog::devlog!("png", "job transport={:?} displaced_jobs={lost_jobs} displaced_promotions={lost_promotions:?} rejected={} priority_evicted={}",
            transport, self.rejected, self.evicted);
        counters.jobs_rejected = self.rejected + self.input.transport_closed.load(Ordering::Relaxed) + self.input.buffer_closed.load(Ordering::Relaxed);
        counters.jobs_evicted = self.evicted + lost_jobs + self.input.buffer_evicted.load(Ordering::Relaxed);
        counters.queue_peak = self.peak;
        counters.jobs_accepted = counters.jobs_offered.saturating_sub(counters.jobs_rejected);
        counters.pending_at_exit = self.jobs.len() + transport.depth;
        let cursors = self.cursor.take().map(|writer| writer.inventory).unwrap_or_default();
        ((counters, self.images, result.map(|()| self.image_progress.finish())), cursors)
    }

    #[cfg(test)]
    pub(super) fn fixture_provenance_prefix(&mut self, rows: u64, bytes: u64) { self.provenance_prefix = ReadablePrefix { rows, bytes }; }

    /// Resume a fully committed fixture journal; never invent a cursor.
    #[cfg(all(test, feature = "dev-log"))]
    pub(super) fn fixture_resume_provenance(&mut self, root: &Path, sequence: u64, images: Vec<ImageFile>) -> io::Result<()> {
        let path = root.join("raw/image_provenance.jsonl");
        let mut rows = crate::package::revocation::rows::Rows::open(&path)?;
        let mut actual = 0;
        let mut published = std::collections::HashSet::new();
        while let Some(row) = rows.next(&|| Ok(()))? {
            actual += 1;
            if row["published"] == true {
                published.insert(row["file"].as_str().ok_or_else(|| io::Error::other("Fixture provenance file missing"))?.to_owned());
            }
        }
        let file = OpenOptions::new().append(true).open(&path)?;
        if actual != sequence || rows.position()? != file.metadata()?.len() {
            return Err(io::Error::other("Fixture provenance sequence/offset mismatch"));
        }
        for image in &images {
            if raw_relative(&image.file).is_none() || !published.remove(&image.file)
                || fs::metadata(root.join(&image.file))?.len() != image.bytes {
                return Err(io::Error::other("Fixture inventory/provenance mismatch"));
            }
        }
        if !published.is_empty() { return Err(io::Error::other("Fixture inventory is incomplete")); }
        self.provenance_prefix = ReadablePrefix { rows: sequence, bytes: rows.position()? };
        self.provenance = Some(file); self.images = images;
        Ok(())
    }

    #[cfg(feature = "dev-log")]
    fn trace_correction_queue(&self, after: bool) {
        // Only bounded owner-local jobs contribute to this queue age.
        let sample = {
            let jobs = &self.jobs;
            jobs.iter().map(|job| job.offered_at).min().map(|oldest| (jobs.len(), oldest.elapsed()))
        };
        if let Some((depth, age)) = sample {
            super::video_diagnostics::owner_record(super::video_diagnostics::Stage::PngCorrectionQueueAge,
                age, [depth as u64, self.provenance_prefix.rows, u64::from(after)]);
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_correct_images(&mut self, session: &WorkerSession) -> Result<u64, ProbeError> {
        self.correct_live_images(session, |_, _| Ok(()))?; Ok(self.image_progress.sequence())
    }

    /// One real queue/encode/publication step for capture integration fixtures.
    /// No rate window, hashing, cancellation or file operation is replaced.
    #[cfg(test)]
    pub(super) fn fixture_step(&mut self, layout: &AttemptLayout, session: &WorkerSession,
        counters: &mut PngCounters,
    ) {
        self.receive_jobs();
        if let Some(mut job) = self.take_job(|| session.finalization_deadline()) {
            if let Some(outcome) = self.process(layout, &mut job, session, counters) {
                let _ = job.reply.try_send(outcome);
                drop(job);
                self.input.completed();
            } else {
                self.jobs.push_front(job);
            }
        }
    }

    fn limits(&mut self, session: &WorkerSession) -> super::pipeline::DrainLimits {
        #[cfg(test)]
        if self.boundaries.is_none() {
            // Standalone image fixtures have no controller boundary input.
            return super::pipeline::DrainLimits {
                segment: session.segment_deadline(),
                finalization: session.finalization_deadline(),
                ..Default::default()
            };
        }
        let boundaries = self.boundaries.as_mut().expect("Stills connects before the PNG worker starts");
        session.capture_drain_limits(boundaries.latest_limits())
    }

    fn drain(&mut self, layout: &AttemptLayout, mut journal: JournalIngress, session: &WorkerSession,
        counters: &mut PngCounters, mut disk: Option<&mut super::controller::disk::Sampler>,
    ) -> Result<(), ProbeError> {
        let _apartment = super::com_apartment()?;
        self.input.wake.bind();
        let notify = session.pipeline_notify();
        notify.connect_png(&self.input.wake);
        let _ = self.input.notifications.set(notify);
        let frequency = clock::frequency()?;
        #[cfg(all(test, feature = "dev-log"))]
        let mut fixture_iterations = 0;
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            self.input.wake.take();
            let disk_due = disk.as_deref_mut().map(|disk| disk.service(session));
            if let Ok((job, reply)) = self.segments.try_recv() {
                reply.send(job.finish(|| self.limits(session).segment));
            }
            if let Some(cursor) = &mut self.cursor { cursor.service(layout); }
            self.receive_jobs();
            if let Some(boundaries) = &mut self.boundaries { boundaries.refresh(); }
            self.rows.receive_inputs();
            #[cfg(feature = "dev-log")] self.trace_correction_queue(false);
            self.correct_live_images(session, |live, revoked| {
                let live = live.clone();
                journal.correct_stills(move |writer| live.correct_current_stills(writer, &revoked))
                    .map_err(io::Error::other)
            })?;
            #[cfg(feature = "dev-log")] self.trace_correction_queue(true);
            #[cfg(test)]
            if let Some((entered, resume)) = &self.fixture_iteration {
                // Disconnection releases the worker during fixture unwinding.
                let _ = entered.send((self.image_progress.evaluated, self.live_wait.pending()));
                let _ = resume.recv();
                #[cfg(all(test, feature = "dev-log"))]
                if self.fixture_measurement_phases {
                    fixture_iterations += 1;
                    super::video_diagnostics::fixture_phase(if fixture_iterations == 1 { "update" } else { "steady" });
                }
            }
            {

        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngRows, [0; 3]);
                self.image_progress.receive_events();
                let pause = self.boundaries.as_mut().and_then(super::pipeline::InputPrefix::pending_pause);
                self.rows.service(&mut journal, session, pause, frequency, Some(&self.image_progress))?;
            }
            let finish = self.limits(session).finalization;
            if let Some(mut job) = self.take_job(|| finish) {
                let outcome = self.process(layout, &mut job, session, counters);
                // A slot that gave up the job after its image was published
                // leaves the file without a row; it is kept and counted at the end.
                if let Some(outcome) = outcome {
                        let _ = job.reply.try_send(outcome);
                    drop(job);
                    self.input.completed();
                } else {
                    self.jobs.push_front(job);
                }
            } else if !self.segments.is_empty() || self.cursor.as_ref().is_some_and(|writer| writer.pending()) {
                continue;
            } else if self.segments.is_drained() && self.ingress.is_drained()
                && self.jobs.is_empty()
            {
                break;
            } else {
                let queued = !self.jobs.is_empty();
                let live_deadline = match self.live.as_ref() {
                    Some(live) if self.live_wait.fence.is_some() => {
                        let clock = session.attempt_origin();
                        super::live_repair::Handle::deadline_from(self.live_wait, clock).map_err(|error| live.failure(error))?
                    }
                    _ => None,
                };
                let deadline = self.jobs.front().map(|job| job.not_before).into_iter().chain(self.rows.next_deadline())
                    .chain(disk_due).chain(live_deadline).chain(self.live.as_ref().map(|_| self.withdrawal_cleanup))
                    .chain(self.live_wait.pending().then(|| session.media_repair_wait_deadline()).flatten())
                    .chain(finish.filter(|_| queued)).min();
                {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngPark, [0; 3]);
                    self.input.wake.wait(deadline);
                }
            }
        }
        self.image_progress.receive_events();
        self.rows.finish(&mut journal, Some(&self.image_progress))
    }

    /// Encode one job and count its wait, its processing time and its
    /// outcome. The first failure of each failure episode is reported once.
    fn process(&mut self, layout: &AttemptLayout, job: &mut Job, session: &WorkerSession, counters: &mut PngCounters)
        -> Option<Outcome>
    {
        #[cfg(test)]
        if let Some((entered, release, notify)) = self.fixture_gate.take() {
            entered.send(()).expect("PNG fixture observer");
            notify.publish(super::pipeline::Event::Png);
            release.recv_timeout(Duration::from_secs(8)).expect("PNG fixture release");
        }


        let started = Instant::now();
        let waited = u64::try_from(started.duration_since(job.offered_at).as_micros()).unwrap_or(u64::MAX);
        counters.queue_wait_max_us = counters.queue_wait_max_us.max(waited);
        let outcome = {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngAttempt, [job.pixels.metadata.id.monitor.0 as u64, job.pixels.metadata.id.epoch.0 as u64, job.id]);
            self.encode(layout, job, session)
        };
        let publication_delay = if matches!(&outcome, Some(Outcome::Saved { .. })) {
            self.session_time(session).and_then(|now| now.0.checked_sub(job.pixels.metadata.source_t_us.0))
                .and_then(|delay| u64::try_from(delay).ok())
        } else { None };
        // This fixture uses artificial source/evidence timestamps. They are
        // valid for policy proofs, but cannot be subtracted from the live QPC.
        #[cfg(test)]
        let publication_delay = if self.fixture_synthetic_source_clock { None } else { publication_delay };
        let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        counters.processing_max_us = counters.processing_max_us.max(elapsed);
        #[cfg(feature = "dev-log")]
        {
            use super::video_diagnostics::{owner_record, Stage};
            let id = [job.pixels.metadata.id.monitor.0 as u64, job.pixels.metadata.id.epoch.0 as u64, job.id];
            owner_record(Stage::PngQueueAge, started.duration_since(job.offered_at), id);
            let stage = match &outcome {
                None => Stage::PngPendingRate,
                Some(Outcome::Saved { reused: true, .. }) => Stage::PngReused,
                Some(Outcome::Saved { .. }) => Stage::PngSaved,
                Some(Outcome::Dropped(_)) => Stage::PngDropped,
                Some(Outcome::Failed { .. }) => Stage::PngFailed,
            };
            owner_record(stage, started.elapsed(), id);
            job.trace.attempts += 1;
            job.trace.processing_us += started.elapsed().as_micros();
            if outcome.is_none() {
                job.trace.rate_pending += 1;
            } else {
                let (status, reason) = match &outcome {
                    Some(Outcome::Saved { reused: true, .. }) => ("reused", String::new()),
                    Some(Outcome::Saved { .. }) => ("saved", String::new()),
                    Some(Outcome::Dropped(reason)) => ("dropped", format!("{reason:?}")),
                    Some(Outcome::Failed { operation, native_code }) => ("failed", format!("{operation}:{native_code:?}")),
                    None => unreachable!(),
                };
                // One terminal line per processed job, never one line per retry.
                crate::devlog::devlog!("png_job", "job={} frame={},{},{} status={status} reason={reason} age_us={} attempts={} rate_pending={} processing_us={} source_us={} receipt_us={}",
                    job.id, job.pixels.metadata.id.monitor.0, job.pixels.metadata.id.epoch.0, job.pixels.metadata.id.sequence.0,
                    job.offered_at.elapsed().as_micros(), job.trace.attempts, job.trace.rate_pending,
                    job.trace.processing_us, job.pixels.metadata.source_t_us.0, job.pixels.metadata.recv_t_us.0);
            }
            if matches!(&outcome, Some(Outcome::Saved { .. })) {
                if let Some(age) = publication_delay {
                    owner_record(Stage::PngSourceAge, Duration::from_micros(age), id);
                }
            }
        }
        let outcome = outcome?;
        if let Outcome::Saved { reused, .. } = &outcome
            && let Some(delay) = publication_delay
        {
            if *reused {
                counters.publication_delay_reused_max_us = counters.publication_delay_reused_max_us.max(delay);
            } else {
                counters.publication_delay_new_max_us = counters.publication_delay_new_max_us.max(delay);
                const BOUNDS: [u64; 9] = [100_000, 250_000, 500_000, 1_000_000, 2_000_000, 5_000_000, 10_000_000, 30_000_000, 60_000_000];
                let bucket = BOUNDS.iter().position(|bound| delay <= *bound).unwrap_or(BOUNDS.len());
                counters.publication_delay_new_histogram[bucket] += 1;
            }
        }

        match &outcome {
            Outcome::Saved { reused: false, .. } => counters.new_images += 1,
            Outcome::Saved { reused: true, .. } => counters.deduplicated_jobs += 1,
            Outcome::Dropped(_) => counters.dropped_at_processing += 1,
            Outcome::Failed { .. } => counters.failed_jobs += 1,
        }
        match &outcome {
            Outcome::Saved { .. } => self.failing = None,
            Outcome::Failed { operation, native_code } if self.failing != Some(*operation) => {
                // One context health row per failure kind episode; each
                // still row keeps its own operation and native code.
                self.failing = Some(*operation);
                session.report_health(HealthKind::StillWriteFailure,
                    Failure::new(FailureComponent::Stills, *operation, *native_code), None, false, self.boundaries.as_mut());
            }
            _ => {}
        }
        Some(outcome)
    }

    /// Image files that no journaled row names: published images whose slot
    /// gave up the job, fell back, was withdrawn or lost its row. The closed
    /// journal remains authoritative for final cleanup.
    fn close_image_counts(&self, counters: &mut PngCounters) {
        let published = self.images.iter()
            .filter(|image| raw_relative(&image.file).is_none_or(|file| !self.rows.references(file)))
            .count();
        counters.unreferenced_images = u64::try_from(published).unwrap_or(u64::MAX);
    }

    fn take_job(&mut self, finish: impl FnOnce() -> Option<Instant>) -> Option<Job> {
        let now = Instant::now();
        let job = self.jobs.front()?;
        let policy = &job.policy;
        let runnable = job.cancelled.load(Ordering::Acquire) || policy.exempt || now >= job.not_before
            || finish().is_some_and(|at| Instant::now() >= at);
        #[cfg(feature = "dev-log")]
        {
            use super::video_diagnostics::{owner_record, Stage};
            let id = [job.pixels.metadata.id.monitor.0 as u64, job.pixels.metadata.id.epoch.0 as u64, job.id];
            owner_record(Stage::PngQueued, now.duration_since(job.offered_at), id);
            let reason = if runnable { Stage::PngReady }
                else if !policy.exempt && now < job.not_before { Stage::PngBlockedRate } else { Stage::PngReady };
            owner_record(reason, now.duration_since(job.offered_at), id);
        }
        if runnable { self.jobs.pop_front() } else { None }
    }

    /// Encode one job. An unexpected exit of the encoder is an auxiliary
    /// activity loss (§6.2 row 16): it is reported once, this and every later
    /// job resolves as `png_worker_unavailable`, and the still journal and the
    /// recording continue. Journal failures stay attempt failures (row 1).
    fn encode(&mut self, layout: &AttemptLayout, job: &mut Job, session: &WorkerSession) -> Option<Outcome> {
        if !self.encoder_lost {
            match catch_unwind(AssertUnwindSafe(|| self.save(layout, job, session))) {
                Ok(outcome) => return outcome,
                Err(_) => {
                    self.encoder_lost = true;
                    let failure = Failure::new(FailureComponent::Stills, "Encode and publish a still image", None);
                    session.report_health(HealthKind::AuxiliaryActivityLoss, failure, None, true, self.boundaries.as_mut());
                    session.report_fault(FaultReport::activity(LostActivity::Auxiliary, failure, None, self.session_time(session)));
                }
            }
        }
        Some(Outcome::Dropped(Dropped::PngWorkerUnavailable))
    }

    fn prove_publication(&mut self, layout: &AttemptLayout, reference: &ArtifactRef,
        metadata: &crate::capture::frame::FrameMetadata, session: &WorkerSession, published: bool) -> io::Result<()> {
        crate::platform::windows::trace_result!(PngProvenance, [metadata.id.monitor.0 as u64, metadata.id.epoch.0 as u64, metadata.id.sequence.0], {
        let result: io::Result<()> = (|| {
            if self.provenance.is_none() {
                self.provenance = Some(File::create_new(layout.root().join("raw/image_provenance.jsonl"))?);
            }
            let sequence = self.provenance_prefix.rows.checked_add(1).ok_or_else(|| io::Error::other("Image provenance sequence overflow"))?;
            let source = metadata.capture_source;
            let row = serde_json::json!({"seq":sequence, "published":published, "file":reference.relative_uri(), "admission_epoch":metadata.admission,
                "capture_source":source, "approval_generation":metadata.approval_generation,
                "frame_id":metadata.id, "source_t_us":metadata.source_t_us, "recv_t_us":metadata.recv_t_us,
                "source_uncertainty_us":metadata.source_uncertainty_us});
            let file = self.provenance.as_mut().ok_or_else(|| io::Error::other("Missing image provenance owner"))?;
            let mut encoded = serde_json::to_vec(&row).map_err(io::Error::other)?;
            encoded.push(b'\n');
            let bytes = self.provenance_prefix.bytes.checked_add(encoded.len() as u64)
                .ok_or_else(|| io::Error::other("Image provenance size overflow"))?;
            // This attempt-local reader opens only the prefix of complete writes.
            file.write_all(&encoded)?;
            self.provenance_prefix = ReadablePrefix { rows: sequence, bytes };
            Ok(())
        })();
        if let Err(error) = &result {
            let failure = crate::CaptureError::owned(FailureComponent::Journal, "Persist image publication provenance", error.raw_os_error(), error.to_string());
            session.report_fault(FaultReport::attempt(&failure));
        }
        result
    
        })
    }

    fn save(&mut self, layout: &AttemptLayout, job: &mut Job, session: &WorkerSession) -> Option<Outcome> {
        let cancelled = Arc::clone(&job.cancelled);
        let expired = |worker: &mut Self| cancelled.load(Ordering::Acquire)
            || worker.limits(session).finalization.is_some_and(|deadline| Instant::now() >= deadline);
        if expired(self) { return Some(Outcome::Dropped(Dropped::Deadline)); }
        let metadata = job.pixels.metadata.clone();
        let policy = job.policy.clone();
        let bounds = if metadata.capture_source == crate::package::metadata::SelectedSourceKind::Ordinary {
            match super::repair::capture_bounds(metadata.source_t_us, metadata.source_uncertainty_us) {
                Ok(bounds) => Some(bounds),
                Err(error) => return Some(failed("capture_bounds", error)),
            }
        } else { None };
        if let (Some(bounds), Some(bans)) = (bounds, &mut self.bans)
            && bans.latest().ordinary_prohibited(metadata.admission, bounds) {
            return Some(Outcome::Dropped(Dropped::ApprovalSuppressed));
        }
        let mut checked_capture = bounds.and(self.live.as_ref()).map(|_| 0);
        let coverage = &policy.coverage;
        let mut check_withdrawals = |progress: &mut super::live_repair::ImageProgress| -> Result<(), Outcome> {
            if !metadata.covered() || coverage.as_ref().is_some_and(|coverage| !coverage.allows()) {
                return Err(Outcome::Dropped(Dropped::ApprovalSuppressed));
            }
            if let Some(checked) = checked_capture.as_mut() {
                progress.receive_events();
                if *checked != progress.withdrawal_revision() {
                    if progress.withdrawn(metadata.id) { return Err(Outcome::Dropped(Dropped::ApprovalSuppressed)); }
                    *checked = progress.withdrawal_revision();
                }
            }
            Ok(())
        };
        if let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
        let digest = *job.digest.get_or_insert_with(|| {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngHash, [metadata.id.monitor.0 as u64, metadata.id.epoch.0 as u64, job.id]);
            digest(&job.pixels)
        });
        let kind = ArtifactKind::StillImage(digest);
        let image = layout.path(kind);
        let reference = ArtifactRef { attempt: layout.id().clone(), kind };
        // The filesystem of this unique attempt is the successful-image index.
        // Temporary images have a disjoint name and cannot produce a hit.
        match image.metadata() {
            Ok(meta) if !meta.is_file() || meta.len() == 0 => {
                return Some(failed("check_image_path", io::Error::from(io::ErrorKind::InvalidData)));
            }
            Ok(_) => {
                if let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
                if expired(self) { return Some(Outcome::Dropped(Dropped::Deadline)); }
                if let Err(error) = self.prove_publication(layout, &reference, &metadata, session, true) {
                    return Some(failed("persist_image_provenance", error));
                }
                // Persisting provenance can block while this exact ordinary capture is withdrawn.
                if metadata.capture_source == crate::package::metadata::SelectedSourceKind::Ordinary && let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
                return Some(Outcome::Saved { reference, reused: true, capture_revision: checked_capture });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Some(failed("check_image_path", error)),
        }
        let admitted = self.rate.admits(metadata.id.monitor);
        if !policy.exempt && !admitted {
            // Return to the queue: the journal and exempt jobs keep running.
            job.not_before = self.rate.next_admission(metadata.id.monitor).expect("a full rate window owns timestamps");
            return None;
        }

        if let Err(error) = self.prove_publication(layout, &reference, &metadata, session, false) {
            return Some(failed("persist_image_provenance", error));
        }
        let temporary = image.with_extension("png.pending");
        let file = match OpenOptions::new().create_new(true).write(true).open(&temporary) {
            Ok(file) => file,
            Err(error) => return Some(failed("create_temporary_image", error)),
        };
        let result = write_png(file, &job.pixels, &self.input).and_then(|bytes| {
            if expired(self) { return Err(Outcome::Dropped(Dropped::Deadline)); }
            check_withdrawals(&mut self.image_progress)?;
            move_new(&temporary, &image).map_err(|error| failed("publish_image", error))?;
            Ok(bytes)
        });
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(outcome) => {
                let _ = fs::remove_file(&temporary);
                return Some(outcome);
            }
        };
        if !policy.exempt {
            self.rate.record(metadata.id.monitor);
        }
        self.images.push(ImageFile { file: reference.relative_uri(), bytes,
            width: metadata.extent.width.get(), height: metadata.extent.height.get() });
        // A withdrawal crossing rename suppresses this use. The digest stays
        // inventoried until its references have been reconciled.
        if let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
        if metadata.capture_source == crate::package::metadata::SelectedSourceKind::Elevated && let Err(error) = self.prove_publication(layout, &reference, &metadata, session, true) {
            return Some(failed("persist_image_provenance", error));
        }
        Some(Outcome::Saved { reference, reused: false, capture_revision: checked_capture })
    }
}

/// The content digest of a still: its packed BGRA pixels, extent and color.
fn digest(pixels: &Pixels) -> ImageDigest {
    let metadata = &pixels.metadata;
    let mut hash = blake3::Hasher::new();
    hash.update(b"screen-fix-still\0v1\0packed-bgra8\0");
    hash.update(&metadata.extent.width.get().to_le_bytes());
    hash.update(&metadata.extent.height.get().to_le_bytes());
    hash.update(&[match metadata.color {
        CaptureColor::Sdr => 1,
        CaptureColor::HdrToneMappedToSdr => 2,
        CaptureColor::HdrSystemBgra8 => 3,
    }]);
    hash.update(pixels.bgra());
    ImageDigest(*hash.finalize().as_bytes())
}

/// Encode `pixels` as an RGBA PNG into the new temporary `file`, sync it and
/// return its size. The pixels are converted to RGBA in place; the file is
/// closed on return.
fn write_png(mut file: File, pixels: &Pixels, progress: &Queue) -> Result<u64, Outcome> {
        crate::platform::windows::trace_result!(PngWrite, [pixels.metadata.id.monitor.0 as u64, pixels.metadata.id.epoch.0 as u64, pixels.metadata.id.sequence.0], {
    let (width, height) = (pixels.metadata.extent.width.get(), pixels.metadata.extent.height.get());
    let mut encoder = png::Encoder::new(ProgressWriter { file: &mut file, progress }, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|_| png_failure())?;
    // PNG takes RGBA. Keep the shared source in its original BGRA layout.
    let stride = (width as usize).checked_mul(4).ok_or_else(png_failure)?;
    let mut rgba = vec![0; stride];
    let mut stream = writer.stream_writer().map_err(|_| png_failure())?;
    for bgra in pixels.bgra().chunks_exact(stride) {
        for (src, dst) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
            dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
        }
        stream.write_all(&rgba).map_err(|_| png_failure())?;
    }
    stream.finish().map_err(|_| png_failure())?;
    writer.finish().map_err(|_| png_failure())?;
    {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngSync, [pixels.metadata.id.monitor.0 as u64, pixels.metadata.id.epoch.0 as u64, pixels.metadata.id.sequence.0 as u64]);
    file.sync_all().map_err(|error| failed("flush_image", error))?;
    }
    file.metadata().map(|meta| meta.len()).map_err(|error| failed("inspect_image", error))

        })
    }

/// Successful output writes are useful progress even during a slow encode.
struct ProgressWriter<'a> { file: &'a mut File, progress: &'a Queue }
impl io::Write for ProgressWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = io::Write::write(self.file, bytes)?;
        if written != 0 {
            if let Some(writes) = self.progress.writes.get() { writes.send(Instant::now()); }
        }
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> { io::Write::flush(self.file) }
}

fn png_failure() -> Outcome {
    Outcome::Failed { operation: "encode_png", native_code: None }
}

fn failed(operation: &'static str, error: io::Error) -> Outcome {
    Outcome::Failed { operation, native_code: error.raw_os_error() }
}

fn move_new(source: &Path, destination: &Path) -> io::Result<()> {
    // Same-directory move without REPLACE_EXISTING preserves immutability.
    super::move_file(source, destination, false)
}


#[cfg(test)]
mod burst_tests {
    use super::*;
    use super::super::readback::{BURST_IMAGES, fixture_pixels};

    #[test]
    fn only_positive_png_writes_replace_the_pending_progress_time() {
        let path = std::env::temp_dir().join(format!("screen-fix-write-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let (inbox, _rows, _worker) = Worker::new(1);
        let (sender, mut writes) = channel::channel_with_capacity(Default::default(), 1);
        inbox.connect_writes(sender);
        {
            let mut file = File::create_new(&path).unwrap();
            let mut writer = ProgressWriter { file: &mut file, progress: &inbox.0 };
            assert_eq!(writer.write(&[]).unwrap(), 0);
            writer.flush().unwrap();
            assert!(writes.try_recv().is_err());

            writer.write_all(b"a").unwrap();
            let before_second = Instant::now();
            writer.write_all(b"b").unwrap();
            let after_second = Instant::now();
            writer.flush().unwrap();
            assert_eq!(writes.counts().evicted, 1);
            assert!((before_second..=after_second).contains(&writes.try_recv().unwrap()));
            assert!(writes.try_recv().is_err());
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn full_monitor_buffers_survive_cpu_handoff_before_png_admission() {
        use super::super::readback::{Budget, CpuBuffers, DownloadJob, download_queue, fixture_pixels_in};
        let (inbox, _rows, mut worker) = Worker::new(2);
        let (send, mut pending) = download_queue(2).unwrap_or_else(|e| panic!("{e}"));
        let mut tickets = Vec::new();
        let mut pools = Vec::new();
        for monitor in [MonitorId(1), MonitorId(2)] {
            let pool = CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
            let budget = Arc::new(Budget::default());
            for sequence in 0..BURST_IMAGES {
                let mut pixels = fixture_pixels_in(sequence as u64, &pool, &budget);
                pixels.metadata.id.monitor = monitor;
                pixels.metadata.geometry.id.monitor = monitor;
                tickets.push(inbox.request_selected(Arc::new(pixels), Priority::Next, false, None, Some(&send)).unwrap());
            }
            assert!(!pool.available());
            pools.push(pool);
        }
        assert_eq!(send.counts().evicted, 0);
        // Keep PNG parked to exercise its independently bounded ingress.
        for _ in &tickets {
            let Ok(DownloadJob::Selected(selected)) = pending.try_recv() else { panic!("missing selected frame"); };
            selected.submit();
        }
        let displaced = tickets.len() - channel::CAPACITY;
        assert_eq!(worker.ingress.counts().evicted, displaced as u64);
        assert!(tickets[..displaced].iter().all(|t| matches!(t.poll(), Some(Outcome::Dropped(Dropped::Capacity)))));
        assert!(tickets[displaced..].iter().all(|t| t.poll().is_none()));
        worker.receive_jobs();
        drop(worker);
        assert!(pools.iter().all(|p| p.used() == 0));
    }

    #[test]
    fn cancelled_handoff_does_not_displace_a_png_job() {
        use super::super::readback::DownloadJob;
        let (inbox, _rows, mut worker) = Worker::new(1);
        let pixels = Arc::new(fixture_pixels(0));
        let live: Vec<_> = (0..channel::CAPACITY).map(|_| {
            inbox.request(pixels.clone(), Priority::Next, false, None).unwrap()
        }).collect();
        let (downloads, mut received) = channel::channel_with_capacity(Default::default(), 1);
        let cancelled = inbox.request_selected(pixels, Priority::BeforeSeen, false, None, Some(&downloads)).unwrap();
        cancelled.cancel();
        let Ok(DownloadJob::Selected(selected)) = received.try_recv() else { panic!("missing selected frame"); };
        selected.submit();
        assert!(matches!(cancelled.poll(), Some(Outcome::Dropped(Dropped::Deadline))));
        assert_eq!(worker.ingress.counts().evicted, 0);
        live[0].cancel();
        worker.receive_jobs();
        assert!(matches!(live[0].poll(), Some(Outcome::Dropped(Dropped::Deadline))));
        assert_eq!(worker.jobs.len(), live.len() - 1);
        assert!(live[1..].iter().all(|ticket| ticket.poll().is_none()));
    }

    #[test]
    fn selected_frame_keeps_its_ticket_across_cpu_handoff() {
        use super::super::readback::DownloadJob;
        let (inbox, _rows, mut worker) = Worker::new(1);
        let (downloads, mut received) = channel::channel_with_capacity(Default::default(), 1);
        let old = inbox.request_selected(Arc::new(fixture_pixels(0)), Priority::Next, false, None, Some(&downloads)).unwrap();
        let pixels = Arc::new(fixture_pixels(1));
        let current = inbox.request_selected(pixels.clone(), Priority::Next, false, None, Some(&downloads)).unwrap();
        assert!(matches!(old.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        assert!(worker.ingress.is_empty());
        let Ok(DownloadJob::Selected(selected)) = received.try_recv() else { panic!("missing selected frame"); };
        selected.submit();
        current.promote(Priority::BeforeSeen, true, None);
        let Ok(DownloadJob::Promote(update)) = received.try_recv() else { panic!("missing priority update"); };
        update.submit();
        worker.receive_jobs();
        let job = worker.take_job(|| None).unwrap();
        assert!(Arc::ptr_eq(&pixels, &job.pixels));
        assert_eq!(job.policy.priority, Priority::BeforeSeen);
        current.cancel();
        assert!(job.cancelled.load(Ordering::Acquire));
        let closing = inbox.request_selected(pixels, Priority::Next, false, None, Some(&downloads)).unwrap();
        drop(received);
        assert!(matches!(closing.poll(), Some(Outcome::Dropped(Dropped::WorkerClosed))));
    }

    #[test]
    fn promotion_can_displace_its_own_job_but_cannot_restore_it() {
        use super::super::readback::DownloadJob;
        let (inbox, _rows, mut worker) = Worker::new(1);
        let (downloads, mut received) = channel::channel_with_capacity(Default::default(), 1);
        let pixels = Arc::new(fixture_pixels(1));
        let lost = inbox.request_selected(pixels.clone(), Priority::Next, false, None, Some(&downloads)).unwrap();
        lost.promote(Priority::BeforeSeen, true, None);
        assert!(matches!(lost.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        assert_eq!(Arc::strong_count(&pixels), 1);
        let Ok(DownloadJob::Promote(update)) = received.try_recv() else { panic!("missing promotion") };
        update.submit();
        worker.receive_jobs();
        assert!(worker.jobs.is_empty());

        // The same displacement can happen after the CPU handoff. Other jobs
        // using identical pixels retain their own priority and FIFO positions.
        let displaced = inbox.request_selected(pixels.clone(), Priority::Next, false, None, Some(&downloads)).unwrap();
        let Ok(DownloadJob::Selected(job)) = received.try_recv() else { panic!("missing job") };
        assert!(job.submit());
        let survivors: Vec<_> = (1..channel::CAPACITY).map(|_|
            inbox.request_selected(pixels.clone(), Priority::Idle, false, None, None).unwrap()).collect();
        displaced.promote(Priority::BeforeSeen, true, None);
        let Ok(DownloadJob::Promote(update)) = received.try_recv() else { panic!("missing promotion") };
        update.submit();
        assert!(matches!(displaced.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        worker.receive_jobs();
        assert_eq!(worker.jobs.len(), survivors.len());
        for (job, ticket) in worker.jobs.iter().zip(&survivors) {
            assert_eq!(job.id, ticket.id);
            assert_eq!(job.policy.priority, Priority::Idle);
            assert!(!job.policy.exempt);
            assert!(ticket.poll().is_none());
        }
        assert_eq!(inbox.0.buffer_evicted.load(Ordering::Relaxed), 1);
        assert_eq!(inbox.0.transport_evicted.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn displaced_promotion_leaves_the_original_job_unchanged() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let original = inbox.request(fixture_pixels(0), Priority::Idle, false, None).unwrap();
        worker.receive_jobs();
        original.promote(Priority::BeforeSeen, true, None);
        let waiting: Vec<_> = (1..=channel::CAPACITY)
            .map(|id| inbox.request(fixture_pixels(id as u64), Priority::Idle, false, None).unwrap()).collect();
        drop(inbox);
        worker.receive_jobs();
        assert!(worker.ingress.is_drained());
        assert_eq!(worker.ingress.counts().evicted, 1);
        assert_eq!(worker.input.transport_evicted.load(Ordering::Relaxed), 0);
        assert_eq!((worker.rejected, worker.evicted), (0, 0));
        assert_eq!(worker.jobs.len(), waiting.len() + 1);
        for (job, ticket) in worker.jobs.iter().zip(std::iter::once(&original).chain(&waiting)) {
            assert_eq!(job.id, ticket.id);
            assert_eq!(job.policy.priority, Priority::Idle);
            assert!(!job.policy.exempt);
            assert!(ticket.poll().is_none());
        }
    }

    #[test]
    fn fifo_eviction_and_priority_admission_resolve_the_displaced_tickets() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let oldest = inbox.request(fixture_pixels(0), Priority::BeforeSeen, true, None).unwrap();
        let waiting: Vec<_> = (1..=channel::CAPACITY)
            .map(|index| inbox.request(fixture_pixels(index as u64), Priority::Idle, false, None).unwrap()).collect();
        assert!(matches!(oldest.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        worker.receive_jobs();
        assert_eq!(worker.ingress.counts().evicted, 1);
        assert!(worker.ingress.is_empty());
        assert_eq!(worker.jobs.len(), channel::CAPACITY);

        // Fill the original owner allowance with live jobs, without overflowing transport.
        let mut waiting = waiting;
        while waiting.len() < worker.capacity {
            waiting.push(inbox.request(fixture_pixels(waiting.len() as u64 + 1), Priority::Idle, false, None).unwrap());
            worker.receive_jobs();
        }
        let refused = inbox.request(fixture_pixels(99), Priority::Idle, false, None).unwrap();
        worker.receive_jobs();
        assert!(matches!(refused.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        let protected = waiting.last().expect("queued job");
        protected.promote(Priority::BeforeSeen, true, None);
        let admitted = inbox.request(fixture_pixels(100), Priority::Start, false, None).unwrap();
        worker.receive_jobs();
        assert!(matches!(waiting[waiting.len() - 2].poll(), Some(Outcome::Dropped(Dropped::LowerPriority))));
        assert!(admitted.poll().is_none() && protected.poll().is_none());
        assert_eq!((worker.jobs.len(), worker.rejected, worker.evicted), (worker.capacity, 1, 1));
        drop(inbox);
        assert!(worker.ingress.is_drained());
        assert!(worker.segments.is_drained());
    }

    /// Production queue, pacing, hashing, PNG encoding, sync and publication.
    /// GPU capture and real event admission are covered by the Windows T22 run.
    #[cfg(feature = "dev-log")]
    #[test]
    fn pending_rate_attempt_is_measured_without_publishing_or_dropping() {
        let root = std::env::temp_dir().join(format!("screen-fix-png-trace-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let log = crate::devlog::capture_fixture(|| {
            let _diagnostics = super::super::video_diagnostics::OwnerSession::start();
            let (inbox, _rows, mut worker) = Worker::new(1);
            let _ticket = inbox.request(fixture_pixels(100), Priority::Next, false, None).unwrap();
            worker.receive_jobs();
            let mut job = worker.take_job(|| None).unwrap();
            for _ in 0..MAX_NEW_IMAGES { worker.rate.record(MonitorId(1)); }
            let mut counters = PngCounters::default();
            assert!(worker.process(&layout, &mut job, &session, &mut counters).is_none());
            assert!(job.not_before > job.offered_at);
            assert_eq!(job.trace.attempts, 1);
            assert_eq!(job.trace.rate_pending, 1);
            assert_eq!(counters.new_images + counters.failed_jobs + counters.dropped_at_processing, 0);
            assert_eq!(fs::read_dir(root.join("raw/images")).unwrap().count(), 0);
        });
        assert!(log.contains("png_pending_rate=1/"));
        assert!(log.contains("png_attempt=1/"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn isolated_twenty_image_burst_drains_without_rate_loss() {
        let root = std::env::temp_dir().join(format!("screen-fix-burst-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        let mut counters = PngCounters::default();
        let first = Arc::new(fixture_pixels(0));
        let original_digest = digest(&first);
        let tickets: Vec<_> = (0..BURST_IMAGES).map(|index| {
            let pixels = if index == 0 { Arc::clone(&first) } else { Arc::new(fixture_pixels(index as u64)) };
            let ticket = inbox.request(pixels, Priority::Next, false, None).unwrap();
            worker.receive_jobs();
            ticket
        }).collect();
        assert_eq!(worker.rejected, 0);
        let limit = Instant::now() + Duration::from_secs(30);
        let mut completed = 0;
        while completed < BURST_IMAGES {
            assert!(Instant::now() < limit, "burst did not drain");
            if let Some(mut job) = worker.take_job(|| None) {
                let original = job.pixels.metadata.clone();
                if let Some(outcome) = worker.process(&layout, &mut job, &session, &mut counters) {
                    assert!(matches!(outcome, Outcome::Saved { reused: false, .. }));
                    assert_eq!(job.pixels.metadata.id, original.id);
                    assert_eq!(job.pixels.metadata.source_t_us, original.source_t_us);
                    job.reply.try_send(outcome).unwrap();
                    completed += 1;
                } else {
                    worker.jobs.push_front(job);
                }
            } else {
                let due = worker.jobs.iter().map(|job| job.not_before).min().unwrap();
                std::thread::park_timeout(due.saturating_duration_since(Instant::now()));
            }
        }
        for ticket in tickets { assert!(matches!(ticket.poll(), Some(Outcome::Saved { reused: false, .. }))); }
        assert_eq!(counters.new_images, BURST_IMAGES as u64);
        assert_eq!(counters.dropped_at_processing, 0);
        assert_eq!(worker.images.len(), BURST_IMAGES);
        assert!(worker.jobs.is_empty());
        for image in &worker.images {
            let file = root.join(&image.file);
            let mut reader = png::Decoder::new(std::io::BufReader::new(File::open(file).unwrap())).read_info().unwrap();
            let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut decoded).unwrap();
            assert_eq!((info.width, info.height), (8, 6));
            assert_eq!(&decoded[..2], &[93, 17]);
        }
        for _ in 0..MAX_NEW_IMAGES { worker.rate.record(MonitorId(1)); }
        assert_eq!(digest(&first), original_digest, "PNG encoding changed the shared BGRA source");
        let reuse = inbox.request(first, Priority::Next, false, None).unwrap();
        worker.receive_jobs();
        let mut job = worker.take_job(|| None).unwrap();
        let outcome = worker.process(&layout, &mut job, &session, &mut counters).unwrap();
        assert!(matches!(outcome, Outcome::Saved { reused: true, .. }));
        job.reply.try_send(outcome).unwrap();
        assert!(matches!(reuse.poll(), Some(Outcome::Saved { reused: true, .. })));
        assert_eq!(counters.deduplicated_jobs, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_before_promotes_waiting_shared_job_and_bypasses_pacing() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let ticket = inbox.request(fixture_pixels(1), Priority::Next, false, None).unwrap();
        worker.receive_jobs();
        worker.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        ticket.promote(Priority::BeforeSeen, true, None);
        worker.receive_jobs();
        let job = worker.take_job(|| panic!("an exempt job does not require the deadline")).expect("before must not wait for the pacing window");
        let policy = &job.policy;
        assert_eq!(policy.priority, Priority::BeforeSeen);
        assert!(policy.exempt);
    }

    #[test]
    fn e4_png_events_and_finalization_override_rate_wait() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let ticket = inbox.request(fixture_pixels(7), Priority::Next, false, None).unwrap();
        assert!(inbox.0.wake.take());
        worker.receive_jobs();
        worker.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        assert!(worker.take_job(|| None).is_none());
        ticket.promote(Priority::Next, false, None);
        assert!(inbox.0.wake.take());
        assert!(worker.take_job(|| None).is_none());
        let job = worker.take_job(|| Some(Instant::now())).expect("finalization cannot wait for the rate window");
        assert_eq!(job.pixels.metadata.id.sequence.0, 7);
        drop(job);
        ticket.cancel();
        assert!(inbox.0.wake.take());
    }


    #[test]
    fn later_job_cannot_pass_a_blocked_head() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let _first = inbox.request(fixture_pixels(1), Priority::Next, false, None).unwrap();
        let _later = inbox.request(fixture_pixels(2), Priority::BeforeSeen, true, None).unwrap();
        worker.receive_jobs();
        worker.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        assert!(worker.take_job(|| None).is_none());
        worker.jobs.front_mut().unwrap().not_before = Instant::now();
        assert_eq!(worker.take_job(|| None).unwrap().pixels.metadata.id.sequence.0, 1);
        assert_eq!(worker.take_job(|| None).unwrap().pixels.metadata.id.sequence.0, 2);
    }

    #[test]
    fn e4_png_rate_deadline_is_oldest_actual_publication() {
        let mut rate = RateWindow::default();
        let at = Instant::now();
        rate.0.insert(MonitorId(1), [at, at + Duration::from_millis(100)].into_iter().collect());
        assert_eq!(rate.next_admission(MonitorId(1)), Some(at + WINDOW));
        assert_eq!(rate.next_admission(MonitorId(2)), None);
    }

    #[test]
    fn monitor_rate_windows_are_independent() {
        let mut rate = RateWindow::default();
        for _ in 0..MAX_NEW_IMAGES { rate.record(MonitorId(1)); }
        assert!(!rate.admits(MonitorId(1)));
        assert!(rate.admits(MonitorId(2)));
        assert_eq!(rate.0[&MonitorId(1)].len(), MAX_NEW_IMAGES);
    }
}
