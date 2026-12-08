//! The attempt's sole native PNG encoder and image publisher.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, PoisonError, Weak,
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

struct Job {
    #[cfg(feature = "dev-log")]
    trace_id: u64,
    #[cfg(feature = "dev-log")]
    trace: JobTrace,
    offered_at: Instant,
    pixels: Pixels,
    policy: Arc<Mutex<Policy>>,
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
    /// Promotions and scheduler decisions share the original ordering lock.
    /// Queued jobs themselves belong exclusively to the worker.
    selection: Mutex<()>,
    progressed: Mutex<Instant>,
    wake: Arc<super::pipeline::Wake>,
    notifications: OnceLock<super::pipeline::Notify>,
    offered: AtomicU64,
}

impl Default for Queue {
    fn default() -> Self {
        Self { selection: Mutex::new(()), progressed: Mutex::new(Instant::now()),
            wake: Arc::new(super::pipeline::Wake::default()), notifications: OnceLock::new(), offered: AtomicU64::new(0) }
    }
}

impl Queue {
    fn progressed(&self) {
        *self.progressed.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        if let Some(notify) = self.notifications.get() { notify.publish(super::pipeline::Event::Png); }
    }
    fn completed(&self) {
        if let Some(notify) = self.notifications.get() { notify.publish(super::pipeline::Event::Png); }
    }
}

#[derive(Clone)]
pub(super) struct Inbox(Arc<Queue>, channel::Sender<Job>);

impl Inbox {
    /// Real readback/job transitions, never a polling heartbeat.
    pub fn progressed(&self) { self.0.progressed(); }

    pub fn progress_deadline(&self) -> Instant {
        *self.0.progressed.lock().unwrap_or_else(PoisonError::into_inner) + PROGRESS_WAIT
    }

    pub fn request(&self, pixels: Pixels, priority: Priority, exempt: bool, coverage: Option<StillCoverage>) -> Result<Ticket, Dropped> {
        let offered_at = Instant::now();
        let _request = self.0.offered.fetch_add(1, Ordering::Relaxed);
        let (reply, result) = sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let policy = Arc::new(Mutex::new(Policy { coverage, priority, exempt }));
        let job = Job {
            #[cfg(feature = "dev-log")] trace_id: _request,
            #[cfg(feature = "dev-log")] trace: JobTrace::default(),
            offered_at, pixels, policy: Arc::clone(&policy), not_before: offered_at,
            digest: None, reply, cancelled: Arc::clone(&cancelled) };
        match self.1.send_counted(job, |lost| {
            let _ = lost.reply.try_send(Outcome::Dropped(Dropped::Capacity));
        }) {
            channel::Delivery::Closed => return Err(Dropped::WorkerClosed),
            channel::Delivery::Evicted(()) => self.0.completed(),
            channel::Delivery::Queued => {}
        }
        self.0.progressed();
        Ok(Ticket { result, cancelled, policy, queue: Arc::downgrade(&self.0) })
    }
}

/// Dropping an unfinished ticket cancels its job.
pub(super) struct Ticket {
    result: Receiver<Outcome>,
    cancelled: Arc<AtomicBool>,
    policy: Arc<Mutex<Policy>>,
    queue: Weak<Queue>,
}

impl Ticket {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(queue) = self.queue.upgrade() { queue.wake.publish(); }
    }

    pub fn promote(&self, priority: Priority, exempt: bool, coverage: Option<StillCoverage>) {
        let queue = self.queue.upgrade();
        let selection = queue.as_ref().map(|queue| queue.selection.lock().unwrap_or_else(PoisonError::into_inner));
        let mut policy = self.policy.lock().unwrap_or_else(PoisonError::into_inner);
        policy.priority = policy.priority.max(priority);
        policy.exempt |= exempt;
        policy.coverage = coverage;
        drop(policy);
        drop(selection);
        if let Some(queue) = queue { queue.wake.publish(); }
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
    live_policy: Option<super::context::FramePolicy>,
    live_checked: Option<(super::live_repair::Revisions, ReadablePrefix)>,
    image_progress: super::live_repair::ImageProgress,
    live_wait: super::live_repair::WaitFor,
    #[cfg(test)]
    fixture_gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>, super::pipeline::Notify)>,
    #[cfg(test)]
    fixture_iteration: Option<(SyncSender<(u64, bool)>, Receiver<()>)>,
    #[cfg(test)] fixture_synthetic_source_clock: bool,
    #[cfg(all(test, feature = "dev-log"))] fixture_measurement_phases: bool,
    input: Arc<Queue>,
    ingress: channel::Receiver<Job>,
    jobs: VecDeque<Job>,
    capacity: usize,
    rejected: u64,
    evicted: u64,
    peak: usize,
    rows: StillJournal,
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
    /// Images whose authorization was revoked after their rename and whose
    /// removal failed. Such a file is never reused as a deduplicated image.
    revoked: HashSet<ImageDigest>,
}

impl Worker {
    pub fn new(lanes: usize) -> (Inbox, Vec<Rows>, Self) {
        // Each monitor owns at most CPU_IMAGES readback/PNG buffers. The
        // current encode owns one of those buffers too.
        let input = Arc::new(Queue::default());
        let (send, ingress) = channel::channel(input.wake.clone());
        let (rows, journal) = StillJournal::new(lanes, input.wake.clone());
        (Inbox(Arc::clone(&input), send), rows, Self {
            ingress, jobs: VecDeque::new(), capacity: lanes.saturating_mul(super::readback::CPU_IMAGES),
            rejected: 0, evicted: 0, peak: 0,
            input, rows: journal, rate: RateWindow::default(), failing: None, encoder_lost: false, images: Vec::new(), provenance: None, provenance_prefix: ReadablePrefix { rows: 0, bytes: 0 },
            revoked: HashSet::new(), live_policy: None, live_checked: None, image_progress: Default::default(), live_wait: super::live_repair::WaitFor::default(),
            #[cfg(test)] fixture_gate: None,
            #[cfg(test)] fixture_iteration: None,
            #[cfg(test)] fixture_synthetic_source_clock: false,
            #[cfg(all(test, feature = "dev-log"))] fixture_measurement_phases: false,
        })
    }

    /// Admit a finite FIFO batch before selecting jobs or performing disk work.
    pub(super) fn receive_jobs(&mut self) {
        for _ in 0..channel::CAPACITY {
            let Ok(job) = self.ingress.try_recv() else { break; };
            if self.jobs.len() >= self.capacity {
                let selection = self.input.selection.lock().unwrap_or_else(PoisonError::into_inner);
                let priority = job.policy.lock().unwrap_or_else(PoisonError::into_inner).priority;
                let victim = self.jobs.iter().enumerate().rev().map(|(index, queued)| {
                    (index, queued.policy.lock().unwrap_or_else(PoisonError::into_inner).priority)
                }).min_by_key(|(_, value)| *value).filter(|(_, value)| *value < priority);
                if let Some((index, _)) = victim {
                    let lost = self.jobs.remove(index).expect("selected queued PNG");
                    self.evicted += 1;
                    let _ = lost.reply.try_send(Outcome::Dropped(Dropped::LowerPriority));
                } else {
                    self.rejected += 1;
                    let _ = job.reply.try_send(Outcome::Dropped(Dropped::Capacity));
                    drop(selection);
                    self.input.completed();
                    continue;
                }
                drop(selection);
                self.input.completed();
            }
            self.jobs.push_back(job);
            self.peak = self.peak.max(self.jobs.len());
        }
    }

    pub fn attach_live(&mut self, policy: super::context::FramePolicy) -> Result<(), ProbeError> {
        if let Some(live) = policy.live() { self.image_progress.connect(live, self.input.wake.clone()).map_err(|e| super::io_error("Connect PNG correction", e))?; }
        self.live_policy = Some(policy);
        Ok(())
    }

    fn correct_live_images(&mut self, session: &WorkerSession,
        mut reconcile: impl FnMut(&mut super::still_rows::StillJournal, &super::live_repair::Handle, std::collections::BTreeSet<String>)
            -> io::Result<std::collections::BTreeSet<String>>) -> Result<(), ProbeError> {
        crate::platform::windows::trace_result!(PngCorrection, [0; 3], {
        // Stop transfers correction to the package owner, while ordinary PNG
        // requests and journal rows drain under their original limits.
        if session.stop_requested() { self.live_wait = Default::default(); return Ok(()); }
        if !session.started() { return Ok(()); }
        if let Some(policy) = &self.live_policy && let Some(live) = policy.live() {
            let observation = live.observe(policy).map_err(|error| live.failure(error))?;
            if self.live_wait.pending() { live.check_wait().map_err(|error| live.failure(error))?; }
            let observed = (observation.revisions, self.provenance_prefix);
            if self.live_checked != Some(observed) || self.live_wait.reached(observation.time)
                || live.images_dirty(&self.image_progress) {
                self.live_wait = match crate::platform::windows::trace_result!(PngCorrectionActive, [0, 0, self.provenance_prefix.rows], {
                    live.correct_images(&mut self.images, &mut self.image_progress, self.provenance_prefix,
                        |targets| reconcile(&mut self.rows, live, targets))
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

    pub fn run(mut self, layout: &AttemptLayout, journal: JournalIngress, session: &WorkerSession)
        -> (PngCounters, Vec<ImageFile>, Result<(), ProbeError>)
    {
    #[cfg(feature = "dev-log")]
    let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
        let mut counters = PngCounters::default();
        let result = self.drain(layout, journal, session, &mut counters);
        self.image_progress.report_operations();
        self.close_image_counts(layout, &mut counters);
        counters.jobs_offered = self.input.offered.load(Ordering::Relaxed);
        let transport = self.ingress.counts();
        crate::devlog::devlog!("png", "job transport={:?} rejected={} priority_evicted={}", transport, self.rejected, self.evicted);
        counters.jobs_rejected = self.rejected + transport.disconnected;
        counters.jobs_evicted = self.evicted + transport.evicted;
        counters.queue_peak = self.peak;
        counters.jobs_accepted = counters.jobs_offered.saturating_sub(counters.jobs_rejected);
        counters.pending_at_exit = self.jobs.len() + transport.depth;
        (counters, self.images, result)
    }

    #[cfg(test)]
    pub(super) fn fixture_provenance_prefix(&mut self, rows: u64, bytes: u64) { self.provenance_prefix = ReadablePrefix { rows, bytes }; }

    /// Resume a fully committed fixture journal; never invent a cursor.
    #[cfg(all(test, feature = "dev-log"))]
    pub(super) fn fixture_resume_provenance(&mut self, root: &Path, sequence: u64, images: Vec<ImageFile>) -> io::Result<()> {
        let path = root.join("raw/image_provenance.jsonl");
        let mut rows = crate::package::revocation::rows::Rows::open(&path)?;
        let mut actual = 0;
        let mut published = HashSet::new();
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
        self.correct_live_images(session, |_, _, _| Ok(Default::default()))?; Ok(self.image_progress.sequence())
    }

    /// One real queue/encode/publication step for capture integration fixtures.
    /// No rate window, hashing, cancellation or file operation is replaced.
    #[cfg(test)]
    pub(super) fn fixture_step(&mut self, layout: &AttemptLayout, session: &WorkerSession,
        counters: &mut PngCounters,
    ) {
        self.receive_jobs();
        if let Some(mut job) = self.take_job(session.finalization_deadline()) {
            if let Some(outcome) = self.process(layout, &mut job, session, counters) {
                self.input.progressed();
                let _ = job.reply.try_send(outcome);
                drop(job);
                self.input.completed();
            } else {
                self.jobs.push_front(job);
            }
        }
    }

    fn drain(&mut self, layout: &AttemptLayout, mut journal: JournalIngress, session: &WorkerSession,
        counters: &mut PngCounters,
    ) -> Result<(), ProbeError> {
        self.input.wake.bind();
        let notify = session.pipeline_notify();
        notify.connect_png(&self.input.wake);
        let _ = self.input.notifications.set(notify);
        self.rows.open(session);
        let frequency = clock::frequency()?;
        #[cfg(all(test, feature = "dev-log"))]
        let mut fixture_iterations = 0;
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            self.input.wake.take();
            self.receive_jobs();
            self.rows.receive_inputs();
            #[cfg(feature = "dev-log")] self.trace_correction_queue(false);
            self.correct_live_images(session, |rows, live, targets| rows.reconcile_images(&mut journal, live, targets))?;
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
                self.rows.service(&mut journal, session, frequency, self.live_policy.as_ref().and_then(|policy| policy.live()))?;
            }
            if let Some(mut job) = self.take_job(session.finalization_deadline()) {
                let outcome = self.process(layout, &mut job, session, counters);
                // A slot that gave up the job after its image was published
                // leaves the file without a row; it is kept and counted at the end.
                if let Some(outcome) = outcome {
                    self.input.progressed();
                    let _ = job.reply.try_send(outcome);
                    drop(job);
                    self.input.completed();
                } else {
                    self.jobs.push_front(job);
                }
            } else if self.ingress.is_closed() && self.ingress.is_empty()
                && self.jobs.is_empty()
            {
                break;
            } else {
                let queued = !self.jobs.is_empty();
                let live_deadline = match self.live_policy.as_ref().and_then(|policy| policy.live()) {
                    Some(live) => live.deadline(self.live_wait).map_err(|error| live.failure(error))?,
                    None => None,
                };
                let deadline = self.jobs.front().map(|job| job.not_before).into_iter().chain(self.rows.next_deadline())
                    .chain(live_deadline)
                    .chain(session.media_repair_wait_deadline().filter(|_| self.live_wait.pending()))
                    .chain(session.finalization_deadline().filter(|_| queued)).min();
                {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngPark, [0; 3]);
                    self.input.wake.wait(deadline);
                }
            }
        }
        self.rows.finish(&mut journal, self.live_policy.as_ref().and_then(|policy| policy.live()))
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
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngAttempt, [job.pixels.metadata.id.monitor.0 as u64, job.pixels.metadata.id.epoch.0 as u64, job.trace_id]);
            self.encode(layout, job, session)
        };
        let publication_delay = if matches!(&outcome, Some(Outcome::Saved { .. })) {
            session.session_time().and_then(|now| now.0.checked_sub(job.pixels.metadata.source_t_us.0))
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
            let id = [job.pixels.metadata.id.monitor.0 as u64, job.pixels.metadata.id.epoch.0 as u64, job.trace_id];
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
                    job.trace_id, job.pixels.metadata.id.monitor.0, job.pixels.metadata.id.epoch.0, job.pixels.metadata.id.sequence.0,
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
                    Failure::new(FailureComponent::Stills, *operation, *native_code), None, false);
            }
            _ => {}
        }
        Some(outcome)
    }

    /// Image files that no journaled row names: published images whose slot
    /// gave up the job, fell back, was withdrawn or lost its row, and revoked
    /// images whose removal still fails. The files are kept.
    fn close_image_counts(&self, layout: &AttemptLayout, counters: &mut PngCounters) {
        let published = self.images.iter()
            .filter(|image| raw_relative(&image.file).is_none_or(|file| !self.rows.references(file)))
            .count();
        let revoked = self.revoked.iter()
            .filter(|digest| fs::remove_file(layout.path(ArtifactKind::StillImage(**digest)))
                .is_err_and(|error| error.kind() != io::ErrorKind::NotFound))
            .count();
        counters.failed_revoked_removals = u64::try_from(revoked).unwrap_or(u64::MAX);
        counters.unreferenced_images = u64::try_from(published).unwrap_or(u64::MAX)
            .saturating_add(counters.failed_revoked_removals);
    }

    fn take_job(&mut self, finish: Option<Instant>) -> Option<Job> {
        let _selection = self.input.selection.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let job = self.jobs.front()?;
        let policy = job.policy.lock().unwrap_or_else(PoisonError::into_inner);
        let runnable = finish.is_some_and(|at| now >= at) || job.cancelled.load(Ordering::Acquire)
            || policy.exempt || now >= job.not_before;
        #[cfg(feature = "dev-log")]
        {
            use super::video_diagnostics::{owner_record, Stage};
            let id = [job.pixels.metadata.id.monitor.0 as u64, job.pixels.metadata.id.epoch.0 as u64, job.trace_id];
            owner_record(Stage::PngQueued, now.duration_since(job.offered_at), id);
            let reason = if runnable { Stage::PngReady }
                else if !policy.exempt && now < job.not_before { Stage::PngBlockedRate } else { Stage::PngReady };
            owner_record(reason, now.duration_since(job.offered_at), id);
        }
        drop(policy);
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
                    session.report_health(HealthKind::AuxiliaryActivityLoss, failure, None, true);
                    session.report_fault(FaultReport::activity(LostActivity::Auxiliary, failure, None, session.session_time()));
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
            let source = if metadata.coverage.is_some() { crate::package::metadata::SelectedSourceKind::Elevated }
                else { crate::package::metadata::SelectedSourceKind::Ordinary };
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
        let expired = || cancelled.load(Ordering::Acquire)
            || session.finalization_deadline().is_some_and(|deadline| Instant::now() >= deadline);
        if expired() { return Some(Outcome::Dropped(Dropped::Deadline)); }
        let metadata = job.pixels.metadata.clone();
        let policy = job.policy.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let live_policy = self.live_policy.clone();
        let bounds = if metadata.coverage.is_none() {
            match super::repair::capture_bounds(metadata.source_t_us, metadata.source_uncertainty_us) {
                Ok(bounds) => Some(bounds),
                Err(error) => return Some(failed("capture_bounds", error)),
            }
        } else { None };
        let mut checked_capture = bounds.and_then(|_| live_policy.as_ref()?.live()).map(|live| (live, 0));
        let coverage = &policy.coverage;
        let mut authorize = || -> Result<(), Outcome> {
            if !metadata.covered() || coverage.as_ref().is_some_and(|coverage| !coverage.allows()) {
                return Err(Outcome::Dropped(Dropped::ApprovalSuppressed));
            }
            if let (Some(bounds), Some(policy)) = (bounds, &live_policy)
                && policy.ordinary_prohibited(metadata.admission, bounds) {
                return Err(Outcome::Dropped(Dropped::ApprovalSuppressed));
            }
            if let Some((live, checked)) = checked_capture.as_mut() {
                let withdrawn = live.image_withdrawn_since(metadata.id, checked);
                if withdrawn { return Err(Outcome::Dropped(Dropped::ApprovalSuppressed)); }
            }
            Ok(())
        };
        if let Err(outcome) = authorize() { return Some(outcome); }
        let digest = *job.digest.get_or_insert_with(|| {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngHash, [metadata.id.monitor.0 as u64, metadata.id.epoch.0 as u64, job.trace_id]);
            digest(&job.pixels)
        });
        let kind = ArtifactKind::StillImage(digest);
        let image = layout.path(kind);
        let reference = ArtifactRef { attempt: layout.id().clone(), kind };
        // A revoked image left at its digest path is not an inventoried image
        // (§8): it is removed before this job may publish the same digest.
        if self.revoked.contains(&digest) {
            match fs::remove_file(&image) {
                Ok(()) => { self.revoked.remove(&digest); }
                Err(error) if error.kind() == io::ErrorKind::NotFound => { self.revoked.remove(&digest); }
                Err(error) => return Some(failed("remove_revoked_image", error)),
            }
        }
        // The filesystem of this unique attempt is the successful-image index.
        // Temporary images have a disjoint name and cannot produce a hit.
        match image.metadata() {
            Ok(meta) if !meta.is_file() || meta.len() == 0 => {
                return Some(failed("check_image_path", io::Error::from(io::ErrorKind::InvalidData)));
            }
            Ok(_) => {
                if let Err(outcome) = authorize() { return Some(outcome); }
                if expired() { return Some(Outcome::Dropped(Dropped::Deadline)); }
                if let Err(error) = self.prove_publication(layout, &reference, &metadata, session, true) {
                    return Some(failed("persist_image_provenance", error));
                }
                // Persisting provenance can block while this exact ordinary capture is withdrawn.
                if metadata.coverage.is_none() && let Err(outcome) = authorize() { return Some(outcome); }
                return Some(Outcome::Saved { reference, reused: true, capture_revision: checked_capture.map(|(_, revision)| revision) });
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
        let result = write_png(file, &mut job.pixels, &self.input).and_then(|bytes| {
            if expired() { return Err(Outcome::Dropped(Dropped::Deadline)); }
            authorize()?;
            move_new(&temporary, &image).map_err(|error| failed("publish_image", error))?;
            if let Err(outcome) = authorize() {
                fs::remove_file(&image).map_err(|error| {
                    self.revoked.insert(digest);
                    failed("remove_revoked_image", error)
                })?;
                return Err(outcome);
            }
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
        // Successful elevated publication keeps its established auxiliary
        // retention semantics even if its requesting slot later loses the row.
        if metadata.coverage.is_some() && let Err(error) = self.prove_publication(layout, &reference, &metadata, session, true) {
            return Some(failed("persist_image_provenance", error));
        }
        Some(Outcome::Saved { reference, reused: false, capture_revision: checked_capture.map(|(_, revision)| revision) })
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
fn write_png(mut file: File, pixels: &mut Pixels, progress: &Queue) -> Result<u64, Outcome> {
        crate::platform::windows::trace_result!(PngWrite, [pixels.metadata.id.monitor.0 as u64, pixels.metadata.id.epoch.0 as u64, pixels.metadata.id.sequence.0], {
    let (width, height) = (pixels.metadata.extent.width.get(), pixels.metadata.extent.height.get());
    for pixel in pixels.bgra_mut().chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let mut encoder = png::Encoder::new(ProgressWriter { file: &mut file, progress }, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|_| png_failure())?;
    writer.write_image_data(pixels.bgra()).map_err(|_| png_failure())?;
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
        if written != 0 { self.progress.progressed(); }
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
        assert!(worker.ingress.is_closed() && worker.ingress.is_empty());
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
            let mut job = worker.take_job(None).unwrap();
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
        let tickets: Vec<_> = (0..BURST_IMAGES).map(|index| {
            let ticket = inbox.request(fixture_pixels(index as u64), Priority::Next, false, None).unwrap();
            worker.receive_jobs();
            ticket
        }).collect();
        assert_eq!(worker.rejected, 0);
        let limit = Instant::now() + Duration::from_secs(30);
        let mut completed = 0;
        while completed < BURST_IMAGES {
            assert!(Instant::now() < limit, "burst did not drain");
            if let Some(mut job) = worker.take_job(None) {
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
        let reuse = inbox.request(fixture_pixels(0), Priority::Next, false, None).unwrap();
        worker.receive_jobs();
        let mut job = worker.take_job(None).unwrap();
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
        let job = worker.take_job(None).expect("before must not wait for the pacing window");
        let policy = job.policy.lock().unwrap();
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
        assert!(worker.take_job(None).is_none());
        ticket.promote(Priority::Next, false, None);
        assert!(inbox.0.wake.take());
        assert!(worker.take_job(None).is_none());
        let job = worker.take_job(Some(Instant::now())).expect("finalization cannot wait for the rate window");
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
        assert!(worker.take_job(None).is_none());
        worker.jobs.front_mut().unwrap().not_before = Instant::now();
        assert_eq!(worker.take_job(None).unwrap().pixels.metadata.id.sequence.0, 1);
        assert_eq!(worker.take_job(None).unwrap().pixels.metadata.id.sequence.0, 2);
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
