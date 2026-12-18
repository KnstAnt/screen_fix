//! The attempt's sole native PNG encoder and image publisher.

#[cfg(any(test, feature = "dev-log"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Weak,
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    time::{Duration, Instant},
};

use crate::{
    config::PngCompression,
    capture::frame::CaptureColor,
    package::{
        ArtifactKind, ArtifactRef, ImageDigest,
        diagnostics::{Failure, FailureComponent},
        journal::{StillsCorrections, ReadablePrefix},
        metadata::{AttemptLayout, ImageFile, LostActivity, PngCounters},
        outcome::HealthKind,
    },
    protocol::MonitorId,
    platform::windows::controller::WorkerSession,
    session::fault::FaultReport,
};

#[cfg(test)]
use crate::package::journal::{JournalGroup, JournalIngress};
#[cfg(all(test, feature = "dev-log"))]
use crate::package::raw_relative;

use super::{ProbeError, clock, pipeline::channel, readback::Pixels, still_rows::{Rows, StillJournal, Update}};


const MAX_NEW_IMAGES: usize = 6;
// One active still encoder. Coalesce PNG headers, payloads and CRCs before
// reporting file progress. This does not change the PNG chunk size.
pub(super) const PNG_WRITE_BUFFER: usize = 256 * 1024;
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
    WorkerClosed,
    Deadline,
    ApprovalSuppressed,
    /// The PNG encoder stopped for the rest of the attempt (§6.2 row 16).
    PngWorkerUnavailable,
}

#[derive(Debug)]
pub(super) enum Outcome {
    Saved { reference: ArtifactRef, reused: bool },
    Dropped(Dropped),
    Failed { operation: &'static str, native_code: Option<i32> },
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct JobTrace {
    attempts: u64, rate_pending: u64, processing_us: u128,
    #[cfg(test)] deferred_at: Option<Instant>,
}

enum Command {
    Job(Job),
    Promote { id: Weak<Ready>, policy: Policy },
}

pub(super) struct Job {
    #[cfg(feature = "dev-log")]
    trace: JobTrace,
    offered_at: Instant,
    ready: Arc<Ready>,
    policy: Policy,
    not_before: Instant,
    digest: Option<ImageDigest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Policy {
    pub priority: Priority,
    pub exempt: bool,
}

impl Policy {
    pub fn include(&mut self, role: Self) {
        self.priority = self.priority.max(role.priority);
        self.exempt |= role.exempt;
    }
}

#[cfg(any(test, feature = "dev-log"))]
#[derive(Default)]
struct Queue {
    offered: AtomicU64,
    transport_closed: AtomicU64,
}

pub(super) type FinishResult = Result<Option<super::mp4::SegmentToVerify>, ProbeError>;
use super::mp4::handoff;

#[derive(Clone)]
pub(super) struct Inbox {
    commands: Arc<channel::Sender<Command>>,
    #[cfg(any(test, feature = "dev-log"))]
    input: Arc<Queue>,
}

impl Inbox {
    #[cfg(test)]
    pub fn request(&self, pixels: Pixels, priority: Priority, exempt: bool) -> Result<Ticket, Dropped> {
        let (ready, result) = Ready::new(pixels);
        let ticket = ready.ticket(self, result);
        self.submit(ready, priority, exempt)?;
        Ok(ticket)
    }

    pub fn submit(&self, ready: Arc<Ready>, priority: Priority, exempt: bool) -> Result<(), Dropped> {
        let offered_at = Instant::now();
        #[cfg(any(test, feature = "dev-log"))]
        self.input.offered.fetch_add(1, Ordering::Relaxed);
        self.enqueue(Job {
            #[cfg(feature = "dev-log")] trace: JobTrace::default(),
            offered_at, ready, policy: Policy { priority, exempt }, not_before: offered_at,
            digest: None })
    }
    fn enqueue(&self, job: Job) -> Result<(), Dropped> {
        match self.commands.send_counted(Command::Job(job), |_| ()) {
            channel::Delivery::Closed => {
                #[cfg(any(test, feature = "dev-log"))]
                self.input.transport_closed.fetch_add(1, Ordering::Relaxed);
                return Err(Dropped::WorkerClosed);
            }
            channel::Delivery::Queued | channel::Delivery::Evicted(()) => {}
        }
        Ok(())
    }

}

// The result channel belongs to the physical copy. A second consumer
// refers to the same job even when it attaches before PNG has run.
pub(super) struct Ready {
    pixels: Pixels,
    reply: SyncSender<Outcome>,
}

impl Ready {
    pub fn new(pixels: Pixels) -> (Arc<Self>, Receiver<Outcome>) {
        let (reply, result) = sync_channel(1);
        (Arc::new(Self { pixels, reply }), result)
    }

    pub fn ticket(self: &Arc<Self>, png: &Inbox, result: Receiver<Outcome>) -> Ticket {
        Ticket { result, id: Arc::downgrade(self), ingress: Arc::downgrade(&png.commands) }
    }
}

/// Dropping a ticket detaches this reader. The PNG owner retains the job.
pub(super) struct Ticket {
    result: Receiver<Outcome>,
    id: Weak<Ready>,
    ingress: Weak<channel::Sender<Command>>,
}

impl Ticket {
    pub fn promote(&self, priority: Priority, exempt: bool) {
        if let Some(ingress) = self.ingress.upgrade() {
            ingress.send(Command::Promote { id: self.id.clone(), policy: Policy { priority, exempt } });
        }
    }

    pub fn poll(&self) -> Option<Outcome> {
        match self.result.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Disconnected) => {
                let closed = self.ingress.upgrade().is_none_or(|tx| tx.is_closed());
                Some(Outcome::Dropped(if closed { Dropped::WorkerClosed } else { Dropped::Capacity }))
            }
            Err(TryRecvError::Empty) => None,
        }
    }
}

/// Admission instants of successfully published, non-exempt images per monitor.
#[derive(Default)]
struct RateWindow(HashMap<MonitorId, VecDeque<Instant>>);

impl RateWindow {
    /// The left edge is open. Checking the window never reserves a slot.
    fn admits(&mut self, monitor: MonitorId, now: Instant) -> bool {
        let rate = self.0.entry(monitor).or_default();
        while rate.front().is_some_and(|old| now.duration_since(*old) >= WINDOW) {
            rate.pop_front();
        }
        rate.len() < MAX_NEW_IMAGES
    }

    fn next_admission(&self, monitor: MonitorId) -> Option<Instant> {
        self.0.get(&monitor).and_then(|rate| rate.front()).map(|at| *at + WINDOW)
    }

    /// Only the serial PNG owner calls this after successful publication.
    fn record(&mut self, monitor: MonitorId, admitted_at: Instant) {
        self.0.entry(monitor).or_default().push_back(admitted_at);
    }
}

pub(super) struct Worker {
    writes: Option<channel::Sender<Instant>>,
    cursor: Option<super::context::cursor::Writer>,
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
    #[cfg(all(test, feature = "dev-log"))] fixture_measurement_phases: Option<bool>,
    wake: Arc<channel::Wake>,
    #[cfg(any(test, feature = "dev-log"))]
    input: Arc<Queue>,
    ingress: channel::Receiver<Command>,
    jobs: VecDeque<Job>,
    capacity: usize,
    peak: usize,
    #[cfg(test)]
    fixture_rows: Option<(StillJournal, Arc<channel::Wake>, super::live_repair::ImageProgress)>,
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
    #[cfg(test)]
    pub fn new(lanes: usize) -> (Inbox, Vec<Rows>, Self) {
        let wake = Arc::default();
        let (inbox, rows, mut worker, journal) = Self::connect(lanes, Arc::clone(&wake));
        worker.fixture_rows = Some((journal, wake, Default::default()));
        (inbox, rows, worker)
    }

    pub fn connect(lanes: usize, wake: Arc<channel::Wake>) -> (Inbox, Vec<Rows>, Self, StillJournal) {
        // The two spare destinations do not extend the retained PNG queue. The
        // current encode owns one of those buffers too.
        let png_wake = Arc::<channel::Wake>::default();
        #[cfg(any(test, feature = "dev-log"))]
        let input = Arc::new(Queue::default());
        let (send, ingress) = channel::channel(png_wake.clone());
        #[cfg(feature = "dev-log")]
        send.classify(&["Job", "Promote"], |command| match command { Command::Job(_) => 0, Command::Promote { .. } => 1 });
        let (rows, journal) = StillJournal::new(lanes, wake);
        let mut image_progress = super::live_repair::ImageProgress::default();
        image_progress.rows = rows.first().map(Rows::updates);
        (Inbox { commands: Arc::new(send),
            #[cfg(any(test, feature = "dev-log"))] input: input.clone() }, rows, Self {
            writes: None, cursor: None,
            ingress, jobs: VecDeque::new(), capacity: lanes.saturating_mul(super::readback::BURST_IMAGES),
            peak: 0,
            wake: png_wake, #[cfg(any(test, feature = "dev-log"))] input,
            boundaries: None, #[cfg(test)] fixture_rows: None, rate: RateWindow::default(), failing: None, encoder_lost: false, images: Vec::new(), provenance: None, provenance_prefix: ReadablePrefix { rows: 0, bytes: 0 },
            live: None, live_checked: None, image_progress, live_wait: super::live_repair::WaitFor::default(), withdrawal_cleanup: Instant::now() + super::live_repair::CLEANUP_INTERVAL,
            #[cfg(test)] fixture_gate: None,
            #[cfg(test)] fixture_iteration: None,
            #[cfg(test)] fixture_synthetic_source_clock: false,
            #[cfg(all(test, feature = "dev-log"))] fixture_measurement_phases: None,
        }, journal)
    }

    pub fn connect_writes(&mut self, sender: channel::Sender<Instant>) {
        self.writes = Some(sender);
    }

    pub fn connect_boundaries(&mut self, notify: &super::pipeline::Notify) -> Result<(), ProbeError> {
        self.boundaries = Some(notify.connect_still_boundaries()
            .ok_or_else(|| super::unavailable("Connect Stills to recording boundaries"))?);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn fixture_jobs(&self) -> (u64, usize) {
        (self.input.offered.load(Ordering::Relaxed), self.jobs.len())
    }

    #[cfg(test)]
    pub(super) fn fixture_incoming(&self) -> usize { self.ingress.depth() }

    #[cfg(test)]
    pub(super) fn fixture_head(&self) -> (Priority, bool) {
        let policy = self.jobs.front().unwrap().policy;
        (policy.priority, policy.exempt)
    }

    #[cfg(test)]
    pub(super) fn fixture_take_before(&mut self) -> crate::protocol::FrameId {
        self.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        let job = self.take_job(|| panic!("Before must bypass pacing")).expect("Before is runnable");
        assert_eq!(job.policy.priority, Priority::BeforeSeen);
        assert!(job.policy.exempt);
        job.ready.pixels.metadata.id
    }

    /// Admit a finite FIFO batch before selecting jobs or performing disk work.
    pub(super) fn receive_jobs(&mut self) {
        for _ in 0..channel::CAPACITY {
            let job = match self.ingress.try_recv() {
                Ok(Command::Job(job)) => job,
                Ok(Command::Promote { id, policy }) => {
                    if let Some(job) = self.jobs.iter_mut().find(|job| id.as_ptr() == Arc::as_ptr(&job.ready)) {
                        job.policy.include(policy);
                    }
                    continue;
                }
                Err(_) => break,
            };
            if self.jobs.len() >= self.capacity {
                // §37: prefer the oldest job among equal priorities. The
                // transport has already applied its independent FIFO policy.
                let victim = self.jobs.iter().enumerate().rev()
                    .min_by_key(|(_, queued)| queued.policy.priority);
                let Some((index, old)) = victim else { continue };
                if job.policy.priority <= old.policy.priority { continue; }
                self.jobs.remove(index);
            }
            self.jobs.push_back(job);
            self.peak = self.peak.max(self.jobs.len());
        }
    }

    pub fn attach_live(&mut self, policy: &super::context::FramePolicy) -> Result<(), ProbeError> {
        if let Some(live) = policy.live() { self.image_progress.connect(live, self.wake.clone()).map_err(|e| super::io_error("Connect PNG correction", e))?; }
        self.image_progress.bans = Some(policy.connect_bans(self.wake.clone()));
        #[cfg(test)]
        if let Some((_, wake, progress)) = &mut self.fixture_rows { progress.bans = Some(policy.connect_bans(wake.clone())); }
        self.live = policy.live().cloned();
        Ok(())
    }

    fn origin(&self, _session: &WorkerSession) -> Option<crate::protocol::ClockOrigin> {
        // Standalone fixtures have no controller/pipeline connection.
        #[cfg(test)]
        if self.boundaries.is_none() { return _session.attempt_origin(); }
        self.boundaries.as_ref()?.origin()
    }

    fn session_time(&self, session: &WorkerSession) -> Option<crate::protocol::SessionTimeUs> {
        self.origin(session)?.time(clock::qpc().ok()?).ok()
    }

    fn correct_live_images(&mut self, session: &WorkerSession,
        mut reconcile: impl FnMut(&super::live_repair::Handle, super::live_repair::RevokedImages) -> io::Result<()>) -> Result<(), ProbeError> {
        crate::platform::windows::trace_result!(PngCorrection, [0; 3], {
        // Stop transfers correction to the package owner, while ordinary PNG
        // requests and journal rows drain under their original limits.
        if Instant::now() >= self.withdrawal_cleanup {
            self.image_progress.receive_events();
            if let Some(now) = self.session_time(session) {
                if let Some(rows) = &self.image_progress.rows { rows.send(Update::Sweep(now)); }
                self.image_progress.expire(now);
            }
            self.withdrawal_cleanup = Instant::now() + super::live_repair::CLEANUP_INTERVAL;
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
            let Some(clock) = self.origin(session) else { return Ok(()); };
            if ready || self.live_wait.reached(super::live_repair::Handle::observation_at(Some(clock))
                .map_err(|error| live.failure(error))?) {
                self.live_wait = match crate::platform::windows::trace_result!(PngCorrectionActive, [0, 0, self.provenance_prefix.rows], {
                    live.correct_images(clock, &mut self.image_progress, self.provenance_prefix, |revoked| reconcile(live, revoked))
                }).map_err(|error| live.failure(error))? {
                    super::live_repair::ImageCorrection::Complete => Default::default(),
                    super::live_repair::ImageCorrection::Pending(wait) => wait,
                    super::live_repair::ImageCorrection::Stopped => { self.live_wait = Default::default(); return Ok(()); },
                };
                self.live_checked = Some(observed);
                // Only this owner needs to continue a split PNG correction.
                if self.image_progress.has_history_batch() { self.wake.publish(); }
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
    pub(super) fn fixture_measurement_phases(&mut self, idle_update: bool) {
        self.fixture_measurement_phases = Some(idle_update);
        self.fixture_synthetic_source_clock = true;
    }

    #[cfg(test)]
    pub(super) fn fixture_gate(&mut self, entered: std::sync::mpsc::SyncSender<()>, release: std::sync::mpsc::Receiver<()>, notify: super::pipeline::Notify) {
        self.fixture_gate = Some((entered, release, notify));
    }

    pub fn connect_cursor(&mut self, wake: Arc<super::pipeline::Wake>) -> super::context::cursor::Port {
        let (writer, port) = super::context::cursor::Writer::connect(self.wake.clone(), wake);
        self.cursor = Some(writer);
        port
    }

    #[cfg(test)]
    pub fn fixture_journal(&self, path: std::path::PathBuf)
        -> ((JournalGroup, JournalIngress), crate::package::journal::JournalOwner)
    {
        // The Stills poller and its file must share a group and the producer wake.
        let (_, wake, _) = self.fixture_rows.as_ref().expect("standalone still journal");
        let mut group = JournalGroup::default();
        group.wake = wake.clone();
        let (ingress, owner) = group.add(crate::protocol::StreamId::Stills, path, |_| {});
        ((group, ingress), owner)
    }

    #[cfg(test)]
    pub fn run(self, layout: &AttemptLayout, journal: (JournalGroup, JournalIngress), session: &WorkerSession)
        -> super::PngResult
    {
        self.run_fixture(layout, journal, session, |_| Ok(()))
    }

    #[cfg(test)]
    pub fn run_fixture(mut self, layout: &AttemptLayout, (mut group, journal): (JournalGroup, JournalIngress),
        session: &WorkerSession, start: impl FnOnce(handoff::Sender) -> Result<(), ProbeError>) -> super::PngResult
    {
        // Mirror the production PNG thread entry for standalone workers.
        session.bind_correction_input(super::controller::CorrectionOwner::Png);
        let (rows, _, live) = self.fixture_rows.take().expect("standalone still journal");
        let corrections = journal.corrections();
        rows.install(&mut group, journal, session.clone(), live);
        let output = std::thread::scope(|scope| {
            scope.spawn(move || group.finish());
            self.run_with_disk(layout, corrections, session, None, start).0
        });
        if let Err(error) = &output.2 { eprintln!("PNG fixture exited before join: {error}"); }
        output
    }

    pub fn run_with_disk(mut self, layout: &AttemptLayout, journal: StillsCorrections, session: &WorkerSession,
        disk: Option<&mut super::controller::disk::Sampler>,
        start: impl FnOnce(handoff::Sender) -> Result<(), ProbeError>) -> (super::PngResult, Vec<ImageFile>) {
        #[cfg(feature = "dev-log")]
        let _diagnostics = crate::platform::windows::video_diagnostics::OwnerSession::start();
        let mut counters = PngCounters::default();
        #[cfg(feature = "dev-log")]
        let mut batch = crate::devlog::Batch::default();
        let result = (|| {
            let (send, mut segments) = handoff::open(self.wake.clone())?;
            self.wake.bind();
            session.pipeline_notify().connect_png(&self.wake);
            start(send)?;
            let result = self.drain(layout, journal, session, &mut counters, disk, &mut segments);
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!(batch; "png", "segment_finalization={:?} drain_ok={}", segments.counts(), result.is_ok());
            result
        })();
        #[cfg(feature = "dev-log")]
        self.image_progress.report_into(&mut batch);
        #[cfg(any(test, feature = "dev-log"))]
        {
            counters.jobs_offered = self.input.offered.load(Ordering::Relaxed);
            counters.jobs_rejected = self.input.transport_closed.load(Ordering::Relaxed);
            counters.jobs_accepted = counters.jobs_offered.saturating_sub(counters.jobs_rejected);
        }
        #[cfg(feature = "dev-log")]
        let transport = self.ingress.counts();
        #[cfg(feature = "dev-log")]
        let depth = transport.depth;
        #[cfg(not(feature = "dev-log"))]
        let depth = self.ingress.depth();
        #[cfg(feature = "dev-log")]
        {
            for op in self.ingress.operation_counts() { crate::devlog::devlog!(batch; "fifo", "png_command={op:?}"); }
            batch.send();
        }
        counters.queue_peak = self.peak;
        counters.pending_at_exit = self.jobs.len() + depth;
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
    /// No rate window, hashing or file operation is replaced.
    #[cfg(test)]
    pub(super) fn fixture_step(&mut self, layout: &AttemptLayout, session: &WorkerSession,
        counters: &mut PngCounters,
    ) {
        self.receive_jobs();
        if let Some(mut job) = self.take_job(|| session.finalization_deadline()) {
            #[cfg(feature = "dev-log")]
            if let Some(start) = job.trace.deferred_at.take() {
                use super::video_diagnostics::{fixture_sample, Stage};
                let resumed = Instant::now();
                // One interval per deferral, including an early promotion.
                // Time after eligibility belongs to the harness, not the limit.
                let allowed = job.not_before.clamp(start, resumed);
                fixture_sample(Stage::PngRateWait, allowed.duration_since(start).as_micros());
                fixture_sample(Stage::PngRateLate, resumed.duration_since(allowed).as_micros());
            }
            if let Some(outcome) = self.process(layout, &mut job, session, counters) {
                let reply = job.ready.reply.clone();
                drop(job);
                if reply.try_send(outcome).is_ok() {
                    session.pipeline_notify().publish(super::pipeline::Event::Png);
                }
            } else {
                #[cfg(feature = "dev-log")]
                if super::video_diagnostics::fixture_large_frames() {
                    job.trace.deferred_at = Some(Instant::now());
                }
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

    fn drain(&mut self, layout: &AttemptLayout, journal: StillsCorrections, session: &WorkerSession,
        counters: &mut PngCounters, mut disk: Option<&mut super::controller::disk::Sampler>, segments: &mut handoff::Receiver,
    ) -> Result<(), ProbeError> {
        let notify = session.pipeline_notify();
        let mut last_pause = None;
        #[cfg(all(test, feature = "dev-log"))]
        let mut fixture_iterations = 0;
        #[cfg(feature = "dev-log")]
        let mut last_png: Option<(Instant, Instant)> = None;
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            self.wake.take();
            let disk_due = disk.as_deref_mut().map(|disk| disk.service(session));
            #[cfg(feature = "dev-log")]
            let pending = self.jobs.len();
            segments.service(|| self.limits(session).segment,
                #[cfg(feature = "dev-log")] last_png, #[cfg(feature = "dev-log")] pending);
            if let Some(cursor) = &mut self.cursor { cursor.service(layout); }
            self.receive_jobs();
            if let Some(boundaries) = &mut self.boundaries { boundaries.refresh(); }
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
                if let Some(idle_update) = self.fixture_measurement_phases {
                    fixture_iterations += 1;
                    super::video_diagnostics::fixture_phase(if fixture_iterations == 1 { "update" } else { "steady" });
                    // One unchanged iteration before the first publication.
                    if idle_update && fixture_iterations == 1 { continue; }
                }
            }
            let pause = self.boundaries.as_mut().and_then(super::pipeline::InputPrefix::pending_pause);
            if pause != last_pause {
                if let Some(rows) = &self.image_progress.rows { rows.send(Update::Pause(pause)); }
                last_pause = pause;
            }
            let finish = self.limits(session).finalization;
            if let Some(mut job) = self.take_job(|| finish) {
                #[cfg(feature = "dev-log")]
                let png_start = Instant::now();
                let outcome = self.process(layout, &mut job, session, counters);
                #[cfg(feature = "dev-log")]
                { last_png = Some((png_start, Instant::now())); }
                // A slot that gave up the job after its image was published
                // leaves the file without a row; it is kept and counted at the end.
                if let Some(outcome) = outcome {
                    let reply = job.ready.reply.clone();
                    drop(job);
                    if reply.try_send(outcome).is_ok() {
                        notify.publish(super::pipeline::Event::Png);
                    }
                } else {
                    self.jobs.push_front(job);
                }
            } else if !segments.is_empty() || self.cursor.as_ref().is_some_and(|writer| writer.pending()) {
                continue;
            } else if segments.is_drained() && self.ingress.is_drained()
                && self.jobs.is_empty()
            {
                break;
            } else {
                let queued = !self.jobs.is_empty();
                let live_deadline = match self.live.as_ref() {
                    Some(live) if self.live_wait.fence.is_some() => {
                        let clock = self.origin(session);
                        super::live_repair::Handle::deadline_from(self.live_wait, clock).map_err(|error| live.failure(error))?
                    }
                    _ => None,
                };
                let deadline = self.jobs.front().map(|job| job.not_before).into_iter()
                    .chain(disk_due).chain(live_deadline).chain(self.live.as_ref().map(|_| self.withdrawal_cleanup))
                    .chain(self.live_wait.pending().then(|| session.media_repair_wait_deadline()).flatten())
                    .chain(finish.filter(|_| queued)).min();
                {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngPark, [0; 3]);
                    self.wake.wait(deadline);
                }
            }
        }
        Ok(())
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
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngAttempt, [job.ready.pixels.metadata.id.monitor.0 as u64, job.ready.pixels.metadata.id.epoch.0 as u64, job.ready.pixels.metadata.id.sequence.0]);
            self.encode(layout, job, session)
        };
        let publication_delay = if matches!(&outcome, Some(Outcome::Saved { .. })) {
            self.session_time(session).and_then(|now| now.0.checked_sub(job.ready.pixels.metadata.source_t_us.0))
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
            let id = [job.ready.pixels.metadata.id.monitor.0 as u64, job.ready.pixels.metadata.id.epoch.0 as u64, job.ready.pixels.metadata.id.sequence.0];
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
                    job.ready.pixels.metadata.id.sequence.0, job.ready.pixels.metadata.id.monitor.0, job.ready.pixels.metadata.id.epoch.0, job.ready.pixels.metadata.id.sequence.0,
                    job.offered_at.elapsed().as_micros(), job.trace.attempts, job.trace.rate_pending,
                    job.trace.processing_us, job.ready.pixels.metadata.source_t_us.0, job.ready.pixels.metadata.recv_t_us.0);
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

    fn take_job(&mut self, finish: impl FnOnce() -> Option<Instant>) -> Option<Job> {
        let now = Instant::now();
        let job = self.jobs.front()?;
        let policy = &job.policy;
        let runnable = policy.exempt || now >= job.not_before
            || finish().is_some_and(|at| Instant::now() >= at);
        #[cfg(feature = "dev-log")]
        {
            use super::video_diagnostics::{owner_record, Stage};
            let id = [job.ready.pixels.metadata.id.monitor.0 as u64, job.ready.pixels.metadata.id.epoch.0 as u64, job.ready.pixels.metadata.id.sequence.0];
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
        let expired = |worker: &mut Self| worker.limits(session).finalization.is_some_and(|deadline| Instant::now() >= deadline);
        if expired(self) { return Some(Outcome::Dropped(Dropped::Deadline)); }
        let metadata = &job.ready.pixels.metadata;
        let policy = &job.policy;
        // R12 §2 checks intervals once. ALG §13.12 also requires a late
        // individual withdrawal to reach publication, including reuse.
        let check_withdrawals = |progress: &mut super::live_repair::ImageProgress| -> Result<(), Outcome> {
            progress.receive_withdrawals();
            if progress.withdrawn(metadata.id) { return Err(Outcome::Dropped(Dropped::ApprovalSuppressed)); }
            Ok(())
        };
        if let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
        let digest = match job.digest {
            Some(digest) => digest,
            None => {
                let bounds = match super::repair::capture_bounds(metadata.source_t_us, metadata.source_uncertainty_us) {
                    Ok(bounds) => bounds,
                    Err(error) => return Some(failed("capture_bounds", error)),
                };
                if self.image_progress.bans.as_mut().is_some_and(|bans| bans.latest().prohibited(metadata.admission, bounds)) {
                    return Some(Outcome::Dropped(Dropped::ApprovalSuppressed));
                }
                #[cfg(feature = "dev-log")]
                let _timing = crate::platform::windows::video_diagnostics::owner_span(
                    crate::platform::windows::video_diagnostics::Stage::PngHash,
                    [metadata.id.monitor.0 as u64, metadata.id.epoch.0 as u64, metadata.id.sequence.0]);
                let value = digest(&job.ready.pixels);
                job.digest = Some(value);
                value
            }
        };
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
                if expired(self) { return Some(Outcome::Dropped(Dropped::Deadline)); }
                if let Err(error) = self.prove_publication(layout, &reference, metadata, session, true) {
                    return Some(failed("persist_image_provenance", error));
                }
                if let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
                return Some(Outcome::Saved { reference, reused: true });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Some(failed("check_image_path", error)),
        }
        // Each retry gets a fresh instant after deduplication. No other PNG
        // job can enter the encoder while this owner finishes the image.
        let admitted_at = Instant::now();
        if !policy.exempt && !self.rate.admits(metadata.id.monitor, admitted_at) {
            // The same head waits for its monitor’s window or a Before promotion.
            job.not_before = self.rate.next_admission(metadata.id.monitor).expect("a full rate window owns timestamps");
            return None;
        }

        if let Err(error) = self.prove_publication(layout, &reference, metadata, session, false) {
            return Some(failed("persist_image_provenance", error));
        }
        let temporary = image.with_extension("png.pending");
        let file = match OpenOptions::new().create_new(true).write(true).open(&temporary) {
            Ok(file) => file,
            Err(error) => return Some(failed("create_temporary_image", error)),
        };
        let compression = session.config().profile().png_compression();
        let result = write_png(file, &job.ready.pixels, compression, self.writes.as_ref()).and_then(|bytes| {
            if expired(self) { return Err(Outcome::Dropped(Dropped::Deadline)); }
            check_withdrawals(&mut self.image_progress)?;
            crate::platform::windows::trace_result!(PngPublish,
                [metadata.id.monitor.0 as u64, metadata.id.epoch.0 as u64, job.ready.pixels.metadata.id.sequence.0], {
                    move_new(&temporary, &image)
                }).map_err(|error| failed("publish_image", error))?;
            Ok(bytes)
        });
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(outcome) => {
                let _ = fs::remove_file(&temporary);
                return Some(outcome);
            }
        };
        self.images.push(ImageFile { file: reference.relative_uri(), bytes,
            width: metadata.extent.width.get(), height: metadata.extent.height.get() });
        if metadata.capture_source == crate::package::metadata::SelectedSourceKind::Elevated {
            if let Err(error) = self.prove_publication(layout, &reference, metadata, session, true) {
                return Some(failed("persist_image_provenance", error));
            }
        }
        if let Err(outcome) = check_withdrawals(&mut self.image_progress) { return Some(outcome); }
        if !policy.exempt {
            self.rate.record(metadata.id.monitor, admitted_at);
        }
        #[cfg(all(test, feature = "dev-log"))]
        if super::video_diagnostics::fixture_large_frames() {
            use super::video_diagnostics::{fixture_sample, Stage};
            fixture_sample(Stage::PngAfterAdmit, admitted_at.elapsed().as_micros());
        }
        Some(Outcome::Saved { reference, reused: false })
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
/// return its size. Convert one packed row at a time, keeping BGRA intact.
fn write_png(
    mut file: File, pixels: &Pixels, compression: PngCompression, progress: Option<&channel::Sender<Instant>>,
) -> Result<u64, Outcome> {
        crate::platform::windows::trace_result!(PngWrite, [pixels.metadata.id.monitor.0 as u64, pixels.metadata.id.epoch.0 as u64, pixels.metadata.id.sequence.0], {
    let (width, height) = (pixels.metadata.extent.width.get(), pixels.metadata.extent.height.get());
    #[cfg(feature = "dev-log")]
    let started = Instant::now();
    #[cfg(feature = "dev-log")]
    let mut io_time = Duration::ZERO;
    let output = ProgressWriter {
        file: &mut file, progress,
        #[cfg(feature = "dev-log")] io_time: &mut io_time,
    }.buffered();
    let mut encoder = png::Encoder::new(output, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(match compression {
        PngCompression::Fast => png::Compression::Fast,
        PngCompression::Fastest => png::Compression::Fastest,
    });
    let mut writer = encoder.write_header().map_err(png_error)?;
    // PNG takes RGBA. Keep the source in its original BGRA layout.
    let stride = (width as usize).checked_mul(4).ok_or_else(png_failure)?;
    let mut rgba = vec![0; stride];
    let mut stream = writer.stream_writer().map_err(png_error)?;
    #[cfg(all(test, feature = "dev-log"))]
    let mut conversion = super::video_diagnostics::fixture_large_frames().then_some(Duration::ZERO);
    for bgra in pixels.bgra().chunks_exact(stride) {
        #[cfg(all(test, feature = "dev-log"))]
        let row_start = conversion.map(|_| Instant::now());
        for (src, dst) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
            dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
        }
        #[cfg(all(test, feature = "dev-log"))]
        if let (Some(total), Some(start)) = (&mut conversion, row_start) { *total += start.elapsed(); }
        stream.write_all(&rgba).map_err(|e| failed("encode_png", e))?;
    }
    stream.finish().map_err(png_error)?;
    // png 0.18 Writer::finish writes IEND and calls Write::flush on its
    // output. Propagate that flush error before sync_all or publication.
    writer.finish().map_err(png_error)?;
    #[cfg(feature = "dev-log")]
    {
        // The existing png_write is inclusive. These two components partition
        // encoding through finish, before sync, with one sample per image.
        use super::video_diagnostics::{owner_record, Stage};
        let encode = started.elapsed().saturating_sub(io_time);
        let id = [pixels.metadata.id.monitor.0 as u64, pixels.metadata.id.epoch.0 as u64, pixels.metadata.id.sequence.0];
        owner_record(Stage::PngEncode, encode, id);
        owner_record(Stage::PngFileIo, io_time, id);
        #[cfg(test)]
        if let Some(convert) = conversion {
            // Keep the existing inclusive encode measurement. Split it before
            // rounding to microseconds and never count file writes twice.
            let codec = encode.checked_sub(convert).expect("row conversion is inside encode");
            super::video_diagnostics::fixture_sample(Stage::PngConvert, convert.as_micros());
            super::video_diagnostics::fixture_sample(Stage::PngCodec, codec.as_micros());
        }
    }
    {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::PngSync, [pixels.metadata.id.monitor.0 as u64, pixels.metadata.id.epoch.0 as u64, pixels.metadata.id.sequence.0 as u64]);
    file.sync_all().map_err(|error| failed("flush_image", error))?;
    }
    file.metadata().map(|meta| meta.len()).map_err(|error| failed("inspect_image", error))

        })
    }

/// Successful output writes are useful progress even during a slow encode.
struct ProgressWriter<'a> {
    file: &'a mut File,
    progress: Option<&'a channel::Sender<Instant>>,
    #[cfg(feature = "dev-log")] io_time: &'a mut Duration,
}
impl ProgressWriter<'_> {
    fn buffered(self) -> io::BufWriter<Self> {
        io::BufWriter::with_capacity(PNG_WRITE_BUFFER, self)
    }
}

impl io::Write for ProgressWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        #[cfg(feature = "dev-log")]
        let start = Instant::now();
        let written = io::Write::write(self.file, bytes);
        #[cfg(feature = "dev-log")]
        { *self.io_time += start.elapsed(); }
        let written = written?;
        if written != 0 {
            if let Some(writes) = self.progress { writes.send(Instant::now()); }
        }
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        #[cfg(feature = "dev-log")]
        let start = Instant::now();
        let result = io::Write::flush(self.file);
        #[cfg(feature = "dev-log")]
        { *self.io_time += start.elapsed(); }
        result
    }
}

fn png_error(error: png::EncodingError) -> Outcome {
    match error {
        png::EncodingError::IoError(error) => failed("encode_png", error),
        _ => png_failure(),
    }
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
        let (_inbox, _rows, mut worker) = Worker::new(1);
        let (sender, mut writes) = channel::channel_with_capacity(Default::default(), 1);
        worker.connect_writes(sender);
        {
            let mut file = File::create_new(&path).unwrap();
            #[cfg(feature = "dev-log")]
            let mut io_time = Duration::ZERO;
            let mut writer = ProgressWriter { file: &mut file, progress: worker.writes.as_ref(),
                #[cfg(feature = "dev-log")] io_time: &mut io_time };
            assert_eq!(writer.write(&[]).unwrap(), 0);
            writer.flush().unwrap();
            assert!(writes.try_recv().is_err());

            writer.write_all(b"a").unwrap();
            let before_second = Instant::now();
            writer.write_all(b"b").unwrap();
            let after_second = Instant::now();
            writer.flush().unwrap();
            assert_eq!(writes.depth(), 1);
            #[cfg(feature = "dev-log")]
            assert_eq!(writes.counts().evicted, 1);
            assert!((before_second..=after_second).contains(&writes.try_recv().unwrap()));
            assert!(writes.try_recv().is_err());
        }
        drop(worker);
        assert!(writes.is_drained());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn png_buffer_reports_only_file_writes_and_flushes_the_tail() {
        let path = std::env::temp_dir().join(format!("screen-fix-buffer-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let (sender, mut writes) = channel::channel_with_capacity(Default::default(), 1);
        let mut file = File::create_new(&path).unwrap();
        #[cfg(feature = "dev-log")]
        let mut io_time = Duration::ZERO;
        {
            let mut out = ProgressWriter { file: &mut file, progress: Some(&sender),
                #[cfg(feature = "dev-log")] io_time: &mut io_time }.buffered();
            assert_eq!(out.capacity(), 256 * 1024);
            for _ in 0..63 { out.write_all(&[0x5a; 4096]).unwrap(); }
            assert!(writes.try_recv().is_err());
            assert_eq!(out.get_ref().file.metadata().unwrap().len(), 0);
            out.write_all(&[0xa5; 8192]).unwrap();
            assert!(writes.try_recv().is_ok());
            out.flush().unwrap();
            assert!(writes.try_recv().is_ok());
            out.flush().unwrap();
            assert!(writes.try_recv().is_err());
        }
        drop(file);
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(bytes.len(), 65 * 4096);
        assert!(bytes[..63 * 4096].iter().all(|&b| b == 0x5a));
        assert!(bytes[63 * 4096..].iter().all(|&b| b == 0xa5));
    }

    #[test]
    fn both_png_modes_preserve_rgba_pixels() {
        let path = std::env::temp_dir().join(format!("screen-fix-compression-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let pixels = fixture_pixels(7);
        for compression in [PngCompression::Fast, PngCompression::Fastest] {
            write_png(File::create_new(&path).unwrap(), &pixels, compression, None).unwrap();
            let encoded = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(encoded)).read_info().unwrap();
            let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut decoded).unwrap();
            assert_eq!((info.width, info.height), (8, 6));
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(&decoded[..info.buffer_size()], &[93, 17, 7, 255].repeat(8 * 6)[..]);
        }
    }

    #[test]
    fn png_finish_reports_a_rejected_buffered_write_without_progress() {
        let path = std::env::temp_dir().join(format!("screen-fix-flush-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::write(&path, b"unchanged").unwrap();
        let (sender, mut writes) = channel::channel_with_capacity(Default::default(), 1);
        // File::open is read-only. This PNG fits in the buffer, so the first
        // actual write fails while finishing the image.
        let result = write_png(File::open(&path).unwrap(), &fixture_pixels(7), PngCompression::Fast, Some(&sender));
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert!(matches!(result, Err(Outcome::Failed { operation: "encode_png", native_code: Some(_) })));
        assert!(writes.try_recv().is_err());
        assert_eq!(bytes, b"unchanged");
    }

    #[test]
    fn full_monitor_buffers_reach_png_without_a_second_handoff() {
        use super::super::readback::{Budget, CpuBuffers, fixture_pixels_in};
        let (inbox, _rows, mut worker) = Worker::new(2);
        let mut tickets = Vec::new();
        let mut pools = Vec::new();
        for monitor in [MonitorId(1), MonitorId(2)] {
            let pool = CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
            let budget = std::rc::Rc::new(Budget::default());
            for sequence in 0..BURST_IMAGES {
                let mut pixels = fixture_pixels_in(sequence as u64, &pool, &budget);
                pixels.metadata.id.monitor = monitor;
                pixels.metadata.geometry.id.monitor = monitor;
                tickets.push(inbox.request(pixels, Priority::Next, false).unwrap());
            }
            assert_eq!(pool.used(), BURST_IMAGES.min(channel::CAPACITY));
            pools.push(pool);
        }
        let displaced = tickets.len().saturating_sub(channel::CAPACITY);
        assert_eq!(worker.ingress.depth(), tickets.len().min(channel::CAPACITY));
        #[cfg(feature = "dev-log")]
        assert_eq!(worker.ingress.counts().evicted, displaced as u64);
        assert!(tickets[..displaced].iter().all(|t| matches!(t.poll(), Some(Outcome::Dropped(Dropped::Capacity)))));
        assert!(tickets[displaced..].iter().all(|t| t.poll().is_none()));
        worker.receive_jobs();
        drop(worker);
        assert!(pools.iter().all(|p| p.used() == 0));
    }

    #[test]
    fn detached_png_keeps_pixels_until_drop_and_closed_ingress_cannot_publish() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        use super::super::readback::{Budget, CpuBuffers, fixture_pixels_in};
        let pool = CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let pixels = fixture_pixels_in(1, &pool, &std::rc::Rc::new(Budget::default()));
        let first = inbox.request(pixels, Priority::Next, false).unwrap();
        worker.receive_jobs();
        let job = worker.take_job(|| None).unwrap();
        first.promote(Priority::BeforeSeen, true);
        drop(first);
        worker.receive_jobs();
        assert!(worker.jobs.is_empty());
        assert_eq!(pool.used(), 1);
        assert!(matches!(job.ready.reply.try_send(Outcome::Dropped(Dropped::Capacity)),
            Err(std::sync::mpsc::TrySendError::Disconnected(_))));
        drop(job);
        assert_eq!(pool.used(), 0);

        let pending = inbox.request(fixture_pixels(2), Priority::Next, false).unwrap();
        drop(worker);
        let lost = matches!(pending.poll(), Some(Outcome::Dropped(Dropped::WorkerClosed)));
        let rejected = matches!(inbox.request(fixture_pixels(3), Priority::Next, false), Err(Dropped::WorkerClosed));
        println!("PERF_PAUSE png_detach released={} closed_pending={lost} closed_new={rejected}", pool.used() == 0);
        assert!(lost && rejected);
        assert_eq!(inbox.input.offered.load(Ordering::Relaxed), 3);
        assert_eq!(inbox.input.transport_closed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn detached_handoff_uses_the_same_fifo_as_other_png_jobs() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let live: Vec<_> = (0..channel::CAPACITY).map(|_| {
            inbox.request(fixture_pixels(0), Priority::Next, false).unwrap()
        }).collect();
        drop(inbox.request(fixture_pixels(0), Priority::BeforeSeen, false).unwrap());
        assert!(matches!(live[0].poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        assert_eq!(worker.ingress.depth(), live.len());
        #[cfg(feature = "dev-log")]
        assert_eq!(worker.ingress.counts().evicted, 1);
        worker.receive_jobs();
        let kept = live.len().min(worker.capacity);
        assert_eq!(worker.jobs.len(), kept);
        for (i, ticket) in live.iter().enumerate() {
            if (1..kept).contains(&i) { assert!(ticket.poll().is_none()); }
            else { assert!(matches!(ticket.poll(), Some(Outcome::Dropped(Dropped::Capacity)))); }
        }
    }

    #[test]
    fn selected_frame_keeps_its_ticket_and_promotion_order() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let pixels = fixture_pixels(1);
        let bytes = pixels.bgra().as_ptr();
        let current = inbox.request(pixels, Priority::Next, false).unwrap();
        current.promote(Priority::BeforeSeen, true);
        worker.receive_jobs();
        let job = worker.take_job(|| None).unwrap();
        assert_eq!(job.policy.priority, Priority::BeforeSeen);
        assert!(job.policy.exempt);
        drop(current);
        assert_eq!(bytes, job.ready.pixels.bgra().as_ptr());
        let closing = inbox.request(fixture_pixels(2), Priority::Next, false).unwrap();
        drop(worker);
        assert!(matches!(closing.poll(), Some(Outcome::Dropped(Dropped::WorkerClosed))));
    }

    #[test]
    fn promotion_can_displace_its_own_job_but_cannot_restore_it() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let displaced = inbox.request(fixture_pixels(1), Priority::Next, false).unwrap();
        let survivors: Vec<_> = (1..channel::CAPACITY).map(|_|
            inbox.request(fixture_pixels(1), Priority::Idle, false).unwrap()).collect();
        displaced.promote(Priority::BeforeSeen, true);
        assert!(matches!(displaced.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        worker.receive_jobs();
        let kept = survivors.len().min(worker.capacity);
        assert_eq!(worker.jobs.len(), kept);
        for (job, ticket) in worker.jobs.iter().zip(&survivors[..kept]) {
            assert!(ticket.id.ptr_eq(&Arc::downgrade(&job.ready)));
            assert_eq!(job.policy.priority, Priority::Idle);
            assert!(!job.policy.exempt);
            assert!(ticket.poll().is_none());
        }
    }

    #[test]
    fn displaced_promotion_leaves_the_original_job_unchanged() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let original = inbox.request(fixture_pixels(0), Priority::Idle, false).unwrap();
        worker.receive_jobs();
        original.promote(Priority::BeforeSeen, true);
        let waiting: Vec<_> = (1..=channel::CAPACITY)
            .map(|id| inbox.request(fixture_pixels(id as u64), Priority::Idle, false).unwrap()).collect();
        drop(inbox);
        worker.receive_jobs();
        assert!(worker.ingress.is_drained());
        assert!(worker.ingress.is_empty());
        #[cfg(feature = "dev-log")]
        assert_eq!(worker.ingress.counts().evicted, 1);
        let all: Vec<_> = std::iter::once(&original).chain(&waiting).collect();
        let kept = all.len().min(worker.capacity);
        assert_eq!(worker.jobs.len(), kept);
        for (job, ticket) in worker.jobs.iter().zip(&all[..kept]) {
            assert!(ticket.id.ptr_eq(&Arc::downgrade(&job.ready)));
            assert_eq!(job.policy.priority, Priority::Idle);
            assert!(!job.policy.exempt);
            assert!(ticket.poll().is_none());
        }
    }

    #[test]
    fn transport_drops_oldest_and_png_protects_promoted_head_without_reordering() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let oldest = inbox.request(fixture_pixels(0), Priority::BeforeSeen, true).unwrap();
        let waiting: Vec<_> = (1..=channel::CAPACITY)
            .map(|index| inbox.request(fixture_pixels(index as u64), Priority::Idle, false).unwrap()).collect();
        assert!(matches!(oldest.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        worker.receive_jobs();
        #[cfg(feature = "dev-log")]
        assert_eq!(worker.ingress.counts().evicted, 1);
        let mut kept: Vec<_> = waiting.into_iter().take(worker.capacity).collect();
        while kept.len() < worker.capacity {
            kept.push(inbox.request(fixture_pixels(1), Priority::Idle, false).unwrap());
            worker.receive_jobs();
        }
        kept[0].promote(Priority::BeforeSeen, true);
        worker.receive_jobs();
        let newest = inbox.request(fixture_pixels(99), Priority::Idle, false).unwrap();
        worker.receive_jobs();
        assert!(matches!(newest.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        let next = inbox.request(fixture_pixels(100), Priority::Next, false).unwrap();
        worker.receive_jobs();
        assert_eq!(worker.jobs.len(), worker.capacity);
        assert!(matches!(kept.last().unwrap().poll(), Some(Outcome::Dropped(Dropped::Capacity))));
        assert!(next.id.ptr_eq(&Arc::downgrade(&worker.jobs.back().unwrap().ready)));
        assert!(kept[0].id.ptr_eq(&Arc::downgrade(&worker.take_job(|| None).unwrap().ready)));
        drop(inbox);
        assert!(worker.ingress.is_drained());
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
            let _ticket = inbox.request(fixture_pixels(100), Priority::Next, false).unwrap();
            worker.receive_jobs();
            let mut job = worker.take_job(|| None).unwrap();
            for _ in 0..MAX_NEW_IMAGES { worker.rate.record(MonitorId(1), Instant::now()); }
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
    fn r17_cleanup_png_deadline() {
        let before = Instant::now();
        let (_inbox, _rows, mut worker) = Worker::new(1);
        let after = Instant::now();
        let interval = std::time::Duration::from_secs(10);
        assert!((before + interval..=after + interval).contains(&worker.withdrawal_cleanup));
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let due = Instant::now();
        worker.withdrawal_cleanup = due;
        assert!(worker.correct_live_images(&session, |_, _| Ok(())).is_ok());
        assert!((due + interval..=Instant::now() + interval).contains(&worker.withdrawal_cleanup));
    }

    #[test]
    fn accepted_withdrawal_must_survive_sweep_before_a_paced_retry() {
        use crate::protocol::SessionTimeUs;
        let root = std::env::temp_dir().join(format!("screen-fix-sweep-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        let frame = fixture_pixels(1);
        let id = frame.metadata.id;
        let captured = frame.metadata.source_t_us;
        let ticket = inbox.request(frame, Priority::Next, false).unwrap();
        let mut counters = PngCounters::default();
        for _ in 0..MAX_NEW_IMAGES { worker.rate.record(MonitorId(1), Instant::now()); }
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(ticket.poll().is_none());
        assert!(worker.jobs[0].digest.is_some());

        // The individual withdrawal has reached this owner before periodic
        // cleanup. The same head must not publish after the active mark expires.
        worker.image_progress.mark_active(id, captured);
        worker.image_progress.expire(SessionTimeUs(captured.0 + 60_000_001));
        assert!(worker.image_progress.withdrawn(id));
        worker.rate = RateWindow::default();
        worker.jobs.front_mut().unwrap().not_before = Instant::now();
        worker.fixture_step(&layout, &session, &mut counters);
        let outcome = ticket.poll();
        drop(worker);
        fs::remove_dir_all(root).unwrap();
        assert!(matches!(outcome, Some(Outcome::Dropped(Dropped::ApprovalSuppressed))));
        assert_eq!(counters.new_images, 0);
    }

    #[test]
    fn swept_withdrawal_blocks_queued_reuse_but_keeps_an_independent_use() {
        use crate::protocol::SessionTimeUs;
        let root = std::env::temp_dir().join(format!("screen-fix-sweep-reuse-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        let mut counters = PngCounters::default();
        let first = fixture_pixels(1);
        let id = first.metadata.id;
        let captured = first.metadata.source_t_us;
        let saved = inbox.request(first, Priority::Next, false).unwrap();
        worker.fixture_step(&layout, &session, &mut counters);
        let queued = inbox.request(fixture_pixels(1), Priority::BeforeSeen, true).unwrap();
        worker.image_progress.mark_active(id, captured);
        worker.image_progress.expire(SessionTimeUs(captured.0 + 60_000_001));
        // A completed result is already queued. Its late row is corrected by identity.
        assert!(matches!(saved.poll(), Some(Outcome::Saved { reused: false, .. })));
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(matches!(queued.poll(), Some(Outcome::Dropped(Dropped::ApprovalSuppressed))));
        let mut same_bytes = fixture_pixels(1);
        same_bytes.metadata.id.sequence = crate::protocol::FrameSequence(2);
        let independent = inbox.request(same_bytes, Priority::Next, false).unwrap();
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(matches!(independent.poll(), Some(Outcome::Saved { reused: true, .. })));
        assert_eq!(worker.images.len(), 1);
        drop(worker);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn paced_retry_keeps_the_original_intake_and_new_jobs_see_the_ban() {
        let root = std::env::temp_dir().join(format!("screen-fix-late-ban-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let policy = super::super::context::FramePolicy::default();
        let (inbox, _rows, mut worker) = Worker::new(1);
        worker.attach_live(&policy).unwrap_or_else(|e| panic!("{e}"));
        let pixels = fixture_pixels(1);
        let at = pixels.metadata.source_t_us;
        let _first = inbox.request(pixels, Priority::Next, false).unwrap();
        worker.receive_jobs();
        let mut job = worker.take_job(|| None).unwrap();
        let mut counters = PngCounters::default();
        for _ in 0..MAX_NEW_IMAGES { worker.rate.record(MonitorId(1), Instant::now()); }
        assert!(worker.process(&layout, &mut job, &session, &mut counters).is_none());
        let _other = inbox.request(fixture_pixels(2), Priority::Next, false).unwrap();
        worker.receive_jobs();
        let mut revoked = worker.take_job(|| None).unwrap();
        assert!(worker.process(&layout, &mut revoked, &session, &mut counters).is_none());
        let other = &revoked.ready.pixels.metadata;
        worker.image_progress.mark_active(other.id, other.source_t_us);
        policy.foreground_unavailable_at(Some(at));
        worker.image_progress.receive_events();
        assert!(worker.image_progress.bans.as_ref().unwrap().current().rejects(&job.ready.pixels.metadata));
        worker.rate = RateWindow::default();
        assert!(matches!(worker.process(&layout, &mut revoked, &session, &mut counters),
            Some(Outcome::Dropped(Dropped::ApprovalSuppressed))));
        assert!(matches!(worker.process(&layout, &mut job, &session, &mut counters),
            Some(Outcome::Saved { reused: false, .. })));
        let next = inbox.request(fixture_pixels(1), Priority::BeforeSeen, true).unwrap();
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(matches!(next.poll(), Some(Outcome::Dropped(Dropped::ApprovalSuppressed))));
        assert_eq!(worker.images.len(), 1);
        drop(worker);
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
            let pixels = fixture_pixels(index as u64);
            let ticket = inbox.request(pixels, Priority::Next, false).unwrap();
            worker.receive_jobs();
            ticket
        }).collect();
        assert_eq!(worker.jobs.len(), BURST_IMAGES);
        let limit = Instant::now() + Duration::from_secs(30);
        let mut completed = 0;
        while completed < BURST_IMAGES {
            assert!(Instant::now() < limit, "burst did not drain");
            if let Some(mut job) = worker.take_job(|| None) {
                let original = job.ready.pixels.metadata.clone();
                let original_digest = digest(&job.ready.pixels);
                if let Some(outcome) = worker.process(&layout, &mut job, &session, &mut counters) {
                    assert!(matches!(outcome, Outcome::Saved { reused: false, .. }));
                    assert_eq!(job.ready.pixels.metadata.id, original.id);
                    assert_eq!(job.ready.pixels.metadata.source_t_us, original.source_t_us);
                    assert_eq!(digest(&job.ready.pixels), original_digest, "PNG encoding changed the BGRA source");
                    job.ready.reply.try_send(outcome).unwrap();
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
        for _ in 0..MAX_NEW_IMAGES { worker.rate.record(MonitorId(1), Instant::now()); }
        let before_reuse = worker.rate.0.clone();
        let reuse = inbox.request(fixture_pixels(0), Priority::Next, false).unwrap();
        worker.receive_jobs();
        let mut job = worker.take_job(|| None).unwrap();
        let outcome = worker.process(&layout, &mut job, &session, &mut counters).unwrap();
        assert!(matches!(outcome, Outcome::Saved { reused: true, .. }));
        job.ready.reply.try_send(outcome).unwrap();
        assert!(matches!(reuse.poll(), Some(Outcome::Saved { reused: true, .. })));
        assert_eq!(worker.rate.0, before_reuse);
        assert_eq!(counters.deduplicated_jobs, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_before_promotes_waiting_shared_job_and_bypasses_pacing() {
        let root = std::env::temp_dir().join(format!("screen-fix-promote-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let mut counters = PngCounters::default();
        let (inbox, _rows, mut worker) = Worker::new(1);
        let ticket = inbox.request(fixture_pixels(1), Priority::Next, false).unwrap();
        worker.receive_jobs();
        worker.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        ticket.promote(Priority::BeforeSeen, false);
        worker.receive_jobs();
        assert_eq!(worker.fixture_head(), (Priority::BeforeSeen, false));
        assert!(worker.take_job(|| None).is_none());
        ticket.promote(Priority::BeforeSeen, true);
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(matches!(ticket.poll(), Some(Outcome::Saved { reused: false, .. })));
        assert_eq!(worker.fixture_jobs(), (1, 0));
        assert_eq!((counters.new_images, counters.deduplicated_jobs), (1, 0));
        assert_eq!(worker.rate.next_admission(MonitorId(1)), None);
        drop(worker);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn e4_png_events_and_finalization_override_rate_wait() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let ticket = inbox.request(fixture_pixels(7), Priority::Next, false).unwrap();
        assert!(worker.wake.take());
        assert!(ticket.poll().is_none());
        worker.receive_jobs();
        worker.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        assert!(worker.take_job(|| None).is_none());
        ticket.promote(Priority::Next, false);
        assert!(worker.wake.take());
        assert!(worker.take_job(|| None).is_none());
        let job = worker.take_job(|| Some(Instant::now())).expect("finalization cannot wait for the rate window");
        assert_eq!(job.ready.pixels.metadata.id.sequence.0, 7);
        drop(job);
        assert!(matches!(ticket.poll(), Some(Outcome::Dropped(Dropped::Capacity))));
    }


    #[test]
    fn later_job_cannot_pass_a_blocked_head() {
        let (inbox, _rows, mut worker) = Worker::new(1);
        let _first = inbox.request(fixture_pixels(1), Priority::Next, false).unwrap();
        let _later = inbox.request(fixture_pixels(2), Priority::BeforeSeen, true).unwrap();
        worker.receive_jobs();
        worker.jobs.front_mut().unwrap().not_before = Instant::now() + WINDOW;
        assert!(worker.take_job(|| None).is_none());
        worker.jobs.front_mut().unwrap().not_before = Instant::now();
        assert_eq!(worker.take_job(|| None).unwrap().ready.pixels.metadata.id.sequence.0, 1);
        assert_eq!(worker.take_job(|| None).unwrap().ready.pixels.metadata.id.sequence.0, 2);
    }

    #[test]
    fn e4_png_rate_deadline_is_oldest_successful_admission() {
        let mut rate = RateWindow::default();
        let monitor = MonitorId(1);
        let at = Instant::now();
        for index in 0..6 {
            let admitted_at = at + Duration::from_millis(index * 100);
            assert!(rate.admits(monitor, admitted_at));
            rate.record(monitor, admitted_at);
        }
        let due = at + Duration::from_secs(1);
        assert_eq!(rate.next_admission(monitor), Some(due));
        assert_eq!(rate.next_admission(MonitorId(2)), None);
        assert!(!rate.admits(monitor, due - Duration::from_micros(1)));
        assert!(rate.admits(monitor, due));
        rate.record(monitor, due);
        assert!(!rate.admits(monitor, due));
        assert_eq!(rate.next_admission(monitor), Some(due + Duration::from_millis(100)));
    }

    #[test]
    fn png_success_charges_admission_before_file_progress_and_failure_costs_no_slot() {
        let root = std::env::temp_dir().join(format!("screen-fix-admit-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw")).unwrap();
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        let (inbox, _rows, mut worker) = Worker::new(1);
        let (sender, mut writes) = channel::channel_with_capacity(Default::default(), 1);
        worker.connect_writes(sender);
        let mut counters = PngCounters::default();
        // Keep the journal directory, but omit raw/images. A new image gets
        // admitted and then fails to create its temporary file.
        let first = inbox.request(fixture_pixels(42), Priority::Next, false).unwrap();
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(matches!(first.poll(), Some(Outcome::Failed { operation: "create_temporary_image", .. })));
        assert_eq!(worker.rate.next_admission(MonitorId(1)), None);
        assert!(writes.try_recv().is_err());
        fs::create_dir(root.join("raw/images")).unwrap();
        let second = inbox.request(fixture_pixels(43), Priority::Next, false).unwrap();
        let start = Instant::now();
        worker.fixture_step(&layout, &session, &mut counters);
        assert!(matches!(second.poll(), Some(Outcome::Saved { reused: false, .. })));
        assert_eq!((counters.failed_jobs, counters.new_images), (1, 1));
        let written = writes.try_recv().unwrap();
        let admissions = &worker.rate.0[&MonitorId(1)];
        assert_eq!(admissions.len(), 1);
        assert!((start..=written).contains(&admissions[0]));
        drop(worker);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn monitor_rate_windows_are_independent() {
        let mut rate = RateWindow::default();
        for _ in 0..MAX_NEW_IMAGES { rate.record(MonitorId(1), Instant::now()); }
        let now = Instant::now();
        assert!(!rate.admits(MonitorId(1), now));
        assert!(rate.admits(MonitorId(2), now));
        assert_eq!(rate.0[&MonitorId(1)].len(), MAX_NEW_IMAGES);
    }
}

#[cfg(test)]
#[path = "still_png_hash_tests.rs"]
mod hash_tests;
