//! The frames journal merge owner (§6.5): per-monitor lanes merged in
//! (`recv_t_us`, monitor, slot) order.

use std::{
    collections::VecDeque,
    sync::{Arc, atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering}},
    time::{Duration, Instant},
};

use crate::{
    CaptureError,
    devlog::devlog,
    package::{diagnostics::FailureComponent, journal::{Flush, JournalFile, JournalGroup, StreamSummary}, metadata::{UndeliveredFrames, MonitorVideo}},
    protocol::{AdmissionEpoch, MonitorId, QpcFrequency, SessionTimeUs, StreamId},
    platform::windows::{
        ProbeError, clock,
        controller::{AwakeElapsed, AwakeMark, WorkerSession},
        encoder, io_error, slots, unavailable,
    },
    session::{AdmissionBoundary, fault::FaultReport},
};

use super::{segment::Verifying, IDR_ALLOWANCE_US, ROTATION_US, US_PER_SECOND, VERIFICATION_ALLOWANCE_US};

/// Data and all associated rows move through the final lossy hop together.
/// The already bounded Verifying entries provide the original media metadata.
pub(super) struct Packet {
    pub rows: Vec<slots::Row>,
    pub media: Vec<Verifying>,
    pub live: Option<crate::platform::windows::live_repair::Handle>,
}

const MARK_STALLED: &str = "Advance the monitor frames journal mark";
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(100);

/// The row-21 bound T (§6.5) in microseconds: one segment duration, its
/// rotation allowance, the verification allowance and one slot interval at
/// the lowest rate any qualified format can have.
fn mark_stall_us(requested_fps: u32) -> u64 {
    let slot = US_PER_SECOND.div_ceil(u64::from(encoder::min_effective_fps(requested_fps)));
    ROTATION_US.unsigned_abs().saturating_add(IDR_ALLOWANCE_US.unsigned_abs())
        .saturating_add(VERIFICATION_ALLOWANCE_US).saturating_add(slot)
}

/// Rows of one monitor's frames lane: ceil(T × effective fps). Together with
/// the worker's `staged_slots` staging, a monitor's rows can wait T for
/// another monitor's mark without overflow (§6.5 capacity).
fn lane_rows(requested_fps: u32) -> usize {
    let rows = mark_stall_us(requested_fps).saturating_mul(u64::from(encoder::max_effective_fps(requested_fps)))
        .div_ceil(US_PER_SECOND);
    usize::try_from(rows).unwrap_or(usize::MAX)
}


/// The state a mark's tag word encodes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkTag {
    /// No worker has published a mark yet.
    None,
    /// The worker's rows of this epoch below the mark's receipt are in its lane.
    Open(u64),
    /// Every row of this epoch is in the lane and the worker waits for a new opening.
    Closed(u64),
    /// The worker has exited: it produces no further rows.
    Exited,
}

impl MarkTag {
    const NONE: u64 = 0;
    const EXITED: u64 = u64::MAX;

    /// `epoch << 1`, with bit 0 set for a closed epoch.
    fn encode(self) -> u64 {
        match self {
            Self::None => Self::NONE,
            Self::Open(epoch) => epoch << 1,
            Self::Closed(epoch) => epoch << 1 | 1,
            Self::Exited => Self::EXITED,
        }
    }

    fn decode(tag: u64) -> Self {
        match tag {
            Self::NONE => Self::None,
            Self::EXITED => Self::Exited,
            _ if tag & 1 == 1 => Self::Closed(tag >> 1),
            _ => Self::Open(tag >> 1),
        }
    }
}

/// A video worker's progress mark (§6.5); the worker is its only writer.
/// Every row below `receipt` has been offered to its bounded lane; survivors
/// retain that order. The worker stores the other fields, then `receipt`, then `tag`.
pub(super) struct Mark {
    wake: Arc<crate::platform::windows::pipeline::Wake>,
    /// A `MarkTag`, encoded.
    tag: AtomicU64,
    receipt: AtomicI64,
    /// The first slot not yet in the lane.
    slot: AtomicU64,
}

impl Mark {
    fn new(wake: Arc<crate::platform::windows::pipeline::Wake>) -> Self {
        Self { wake, tag: AtomicU64::default(), receipt: AtomicI64::default(), slot: AtomicU64::default() }
    }

    pub(super) fn publish(&self, epoch: AdmissionEpoch, receipt: SessionTimeUs, slot: u64) {
        let tag = MarkTag::Open(epoch.0).encode();
        let changed = self.tag.load(Ordering::Relaxed) != tag || self.receipt.load(Ordering::Relaxed) != receipt.0;
        self.slot.store(slot, Ordering::Relaxed);
        self.receipt.store(receipt.0, Ordering::Release);
        self.tag.store(tag, Ordering::Release);
        if changed { self.wake.publish(); }
    }

    pub(super) fn close(&self, epoch: AdmissionEpoch) {
        self.tag.store(MarkTag::Closed(epoch.0).encode(), Ordering::Release);
        self.wake.publish();
    }

    pub(super) fn exit(&self) {
        self.tag.store(MarkTag::Exited.encode(), Ordering::Release);
        self.wake.publish();
    }

    fn tag(&self) -> MarkTag {
        MarkTag::decode(self.tag.load(Ordering::Acquire))
    }
}

/// One monitor's bounded single-producer lane to the frames merge owner.
#[derive(Clone)]
pub(super) struct Lane {
    monitor: MonitorId,
    pub(super) rows: crate::platform::windows::pipeline::channel::Sender<Packet>,
    pub(super) mark: Arc<Mark>,
}

/// The merge order of a frames row: (`recv_t_us`, monitor, slot).
type RowKey = (SessionTimeUs, MonitorId, u64);

#[derive(Default)]
struct MergeSignals {
    wake: Arc<crate::platform::windows::pipeline::Wake>,
    /// Every video worker has exited.
    finish: AtomicBool,
}

impl MergeSignals {
    fn request_finish(&self) {
        self.finish.store(true, Ordering::Release);
        self.wake.publish();
    }
}

/// Keep the accepted media inventory even when a later journal write fails.
pub(in crate::platform::windows) struct Output {
    pub undelivered: Vec<UndeliveredFrames>,
    pub stream: Result<StreamSummary, ProbeError>,
    pub video: Vec<MonitorVideo>,
}

/// The frames journal owner (§6.5): per-monitor lanes merged in
/// (`recv_t_us`, monitor, slot) order by the same thread that appends the frames file.
pub(in crate::platform::windows) enum JournalCommand {
    FlushWritten,
    Withdrawal { id: crate::protocol::FrameId, captured: SessionTimeUs },
}

#[derive(Clone, Copy)]
pub(in crate::platform::windows) enum FramesAdmission {
    Recording(AdmissionBoundary),
    Closed(AdmissionBoundary),
    Stopped(AdmissionBoundary, super::super::pipeline::DrainLimits),
}

pub(in crate::platform::windows) struct Frames {
    pub(super) rotation: super::super::pipeline::channel::Sender<()>,
    lanes: Vec<Lane>,
    signals: Arc<MergeSignals>,
    pub(in crate::platform::windows) commands: crate::platform::windows::pipeline::channel::Sender<JournalCommand>,
    pub(in crate::platform::windows) corrections: super::super::pipeline::channel::Sender<super::super::live_repair::Prepared>,
    owner: Option<std::sync::mpsc::Receiver<Output>>,
}

impl Frames {
    #[cfg(test)]
    pub(super) fn fixture(monitor: MonitorId) -> (Self, crate::platform::windows::pipeline::channel::Receiver<Packet>) {
        let (rows, received) = crate::platform::windows::pipeline::channel::channel(Arc::new(crate::platform::windows::pipeline::Wake::default()));
        let (flush, _) = crate::platform::windows::pipeline::channel::channel(Arc::new(crate::platform::windows::pipeline::Wake::default()));
        (Self { rotation: super::super::pipeline::channel::channel(Default::default()).0, commands: flush, corrections: super::super::pipeline::channel::channel(Default::default()).0, lanes: vec![Lane { monitor, rows, mark: Arc::new(Mark::new(Default::default())) }],
            signals: Arc::new(MergeSignals::default()), owner: None }, received)
    }

    /// Start the merge owner and register its opening endpoint with the controller.
    pub(in crate::platform::windows) fn spawn(worker: &WorkerSession, path: std::path::PathBuf, mut journals: JournalGroup) -> Result<Self, ProbeError> {
        let requested_fps = worker.config().profile().capture_pace().frames_per_second();
        let rotation = journals.connect_rotation();
        let wake = journals.wake.clone();
        let mut lanes = Vec::new();
        let mut merged = Vec::new();
        for selected in worker.config().monitors() {
            let (rows, taken) = crate::platform::windows::pipeline::channel::channel(wake.clone());
            let mark = Arc::new(Mark::new(wake.clone()));
            lanes.push(Lane { monitor: selected.id, rows, mark: Arc::clone(&mark) });
            merged.push(MergeLane { monitor: selected.id, rows: taken, mark, current: VecDeque::new(), pending_rows: 0, row_limit: lane_rows(requested_fps).saturating_add(1), abandoned: false, watch: None, drain: 0, cutoff: None, released: None });
        }
        let (opening, openings) = crate::platform::windows::pipeline::channel::channel(wake.clone());
        let (flush, flushes) = crate::platform::windows::pipeline::channel::channel(wake.clone());
        let (corrections, prepared) = super::super::pipeline::channel::channel(wake.clone());
        let signals = Arc::new(MergeSignals { wake, ..Default::default() });
        let merge = Merge { published_prefix: None,
            worker: worker.clone(), path, file: None, corrections: prepared, lanes: merged, openings, flushes, signals: Arc::clone(&signals),
            buffered: Instant::now(), disk: Instant::now(),
            opened: None, recording: false, limits: Default::default(), stall: Duration::from_micros(mark_stall_us(requested_fps)),
            published: worker.config().monitors().iter().map(|selected| super::empty_summary(selected.id, requested_fps, false)).collect(), live: None,
        };
        let (finished, owner) = std::sync::mpsc::sync_channel(1);
        worker.start_package_owner("journals", move || {
            merge.worker.bind_correction_input(super::super::controller::CorrectionOwner::History);
            let output = merge.run(&mut journals);
            let _ = finished.send(output);
            journals.finish();
        })
            .map_err(|error| io_error("Start the frames merge owner", error))?;
        let frames = Self { rotation, lanes, signals, commands: flush, corrections, owner: Some(owner) };
        worker.register_frames(opening)?;
        Ok(frames)
    }

    pub(in crate::platform::windows) fn producer(&self, monitor: MonitorId) -> Result<Self, ProbeError> {
        Ok(Self { rotation: self.rotation.clone(), lanes: vec![self.lane(monitor)?.clone()],
            signals: self.signals.clone(), commands: self.commands.clone(), corrections: self.corrections.clone(), owner: None })
    }

    pub(super) fn lane(&self, monitor: MonitorId) -> Result<&Lane, ProbeError> {
        self.lanes.iter().find(|lane| lane.monitor == monitor)
            .ok_or_else(|| unavailable("The selected monitor has no frames lane"))
    }

    pub(super) fn mark_segment_end<'a>(&self, rows: impl Iterator<Item = &'a mut slots::Row>) {
        if let Some(last) = rows.max_by_key(|row| (row.receipt, row.slot)) {
            last.flush_after = true;
        } else {
            self.commands.send(JournalCommand::FlushWritten);
        }
    }

    /// Called after every video worker has exited: the remaining lane rows
    /// are released and the frames ingress closes.
    pub(in crate::platform::windows) fn finish(mut self) -> Result<Output, ProbeError> {
        self.signals.request_finish();
        let owner = self.owner.take().ok_or_else(|| unavailable("The frames merge owner is unavailable"))?;
        owner.recv().map_err(|_| unavailable("The frames merge owner terminated unexpectedly"))
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            self.signals.request_finish();
            let _ = owner.recv();
        }
    }
}

/// Row-21 progress of one lane: the mark's tag, receipt and slot, and the awake mark
/// at which they were last seen to change.
#[derive(Clone, Copy)]
struct Watch {
    progress: (MarkTag, SessionTimeUs, u64),
    since: AwakeMark,
}

struct MergeLane {
    monitor: MonitorId,
    rows: crate::platform::windows::pipeline::channel::Receiver<Packet>,
    mark: Arc<Mark>,
    /// Rows taken from the lane in slot order: the head, or after a row-21
    /// report the rows the lane held then.
    current: VecDeque<AdmittedPacket>,
    pending_rows: usize,
    row_limit: usize,
    drain: usize,
    cutoff: Option<u64>,
    released: Option<RowKey>,
    /// Row 21 was reported: later rows of this worker are discarded.
    abandoned: bool,
    watch: Option<Watch>,
}

struct AdmittedPacket {
    rows: std::vec::IntoIter<slots::Row>,
    media: Vec<Verifying>,
    live: Option<crate::platform::windows::live_repair::Handle>,
}

impl MergeLane {
    fn head(&self) -> Option<&slots::Row> { self.current.front()?.rows.as_slice().first() }

    fn written(&mut self, file: &mut JournalFile, published: &mut Option<crate::package::journal::ReadablePrefix>) -> Result<(), ProbeError> {
        let packet = self.current.front_mut().ok_or_else(|| unavailable("The admitted frames packet is unavailable"))?;
        let row = packet.rows.next().ok_or_else(|| unavailable("The admitted frames row is unavailable"))?;
        let synced = row.flush_after;
        self.pending_rows -= 1;
        if row.encoded && let Some(media) = packet.media.iter_mut().find(|media| row.segment == Some(media.summary.segment)) {
            let picture = row.frame_in_segment.and_then(|number| usize::try_from(number).ok())
                .and_then(|index| media.index.get_mut(index))
                .filter(|expected| expected.slot == row.slot)
                .ok_or_else(|| unavailable("The written frame does not match the verified picture"))?;
            // Carry exactly what the merge accepted, including its final late and timing fields.
            *picture = row;
        }
        if packet.rows.len() == 0 {
            let packet = self.current.pop_front().expect("the admitted packet is current");
            if let Some(live) = packet.live && !packet.media.is_empty() {
                let prefix = if synced { file.flushed_prefix()? } else { file.readable_prefix()? };
                let segments = packet.media.iter().map(|media| (&media.summary, media.index.as_slice()));
                if published.is_some_and(|prior| prior.rows > prefix.rows || prior.bytes > prefix.bytes) {
                    return Err(unavailable("The published Frames prefix regressed"));
                }
                live.register_written_video(segments, file.rewrite_version(), prefix)?;
                *published = Some(prefix);
            }
        }
        Ok(())
    }
}

/// What a monitor's future rows allow: a row ordered before the bound by
/// (`recv_t_us`, monitor) can be released.
#[derive(Clone, Copy)]
enum Constraint {
    /// The worker's published mark; its own lane rows are always below it.
    Mark(SessionTimeUs),
    /// The opening floor (R, X, 0) until the worker publishes a mark of the epoch.
    Floor(SessionTimeUs),
    ClosedThrough(u64),
    Free,
}

impl Constraint {
    fn admits(self, owner: MonitorId, receipt: SessionTimeUs, monitor: MonitorId, epoch: u64) -> bool {
        match self {
            Self::Mark(bound) | Self::Floor(bound) => (receipt, monitor) < (bound, owner),
            Self::ClosedThrough(closed) => epoch <= closed,
            Self::Free => true,
        }
    }
}

struct Merge {
    published_prefix: Option<crate::package::journal::ReadablePrefix>,
    worker: WorkerSession,
    path: std::path::PathBuf,
    file: Option<JournalFile>,
    corrections: super::super::pipeline::channel::Receiver<super::super::live_repair::Prepared>,
    buffered: Instant,
    disk: Instant,
    lanes: Vec<MergeLane>,
    openings: crate::platform::windows::pipeline::channel::Receiver<FramesAdmission>,
    flushes: crate::platform::windows::pipeline::channel::Receiver<JournalCommand>,
    signals: Arc<MergeSignals>,
    /// The latest Opening(e, R).
    opened: Option<AdmissionBoundary>,
    recording: bool,
    limits: super::super::pipeline::DrainLimits,
    stall: Duration,
    published: Vec<MonitorVideo>,
    live: Option<super::super::live_repair::Handle>,
}

impl Merge {
    fn run(mut self, journals: &mut JournalGroup) -> Output {
        self.signals.wake.bind();
        let result = (|| {
            self.file = Some(JournalFile::create(StreamId::Frames, self.path.clone())?);
            self.merge(journals)?;
            self.file.take().ok_or_else(|| unavailable("The frames writer is unavailable"))
        })();
        let result = result.and_then(|file| {
            let stream = file.finish().map_err(ProbeError::from)?;
            for monitor in &mut self.published {
                if monitor.repaired_samples.is_some() {
                    monitor.repaired_samples = Some(monitor.segments.iter().try_fold(0_u64, |sum, segment|
                        sum.checked_add(segment.frame_count).ok_or_else(|| unavailable("The repaired sample count overflowed")))?);
                }
            }
            Ok(stream)
        });
        if let Err(error) = &result {
            self.worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Journal)));
        }
        if let Some(file) = self.file.take() { file.abandon_buffer(); }
        for monitor in &mut self.published { monitor.close_interval(); }
        let undelivered = self.undelivered_frames();
        devlog!("frames", "transport openings={:?} flushes={:?}", self.openings.counts(), self.flushes.counts());
        devlog!("frames", "transport corrections={:?}", self.corrections.counts());
        for lane in &self.lanes {
            devlog!("frames", "transport monitor={} packets={:?} last_written={:?}", lane.monitor.0, lane.rows.counts(), lane.released);
        }
        Output { undelivered, stream: result, video: self.published }
    }

    fn undelivered_frames(&self) -> Vec<UndeliveredFrames> {
        self.lanes.iter().filter(|lane| lane.abandoned).map(|lane| {
            let (first_slot, after_t_us) = lane.released
                .map_or((0, SessionTimeUs(0)), |key| (key.2.saturating_add(1), key.0));
            UndeliveredFrames { monitor: lane.monitor, first_slot, after_t_us }
        }).collect()
    }

    fn merge(&mut self, journals: &mut JournalGroup) -> Result<(), ProbeError> {
        let frequency = clock::frequency()?;
        let mut watched = Instant::now();
        let mut constraints = Vec::with_capacity(self.lanes.len());
        loop {
            self.signals.wake.take();
            let journal_deadline = journals.service();
            // Control precedes rows in this owner. An enqueue is not an ACK.
            self.receive_admission();
            let finishing = self.signals.finish.load(Ordering::Acquire);
            self.receive_packets()?;
            if let Ok(job) = self.corrections.try_recv() {
                let file = self.file.take().ok_or_else(|| unavailable("The frames writer is unavailable"))?;
                let (file, prefix) = job.apply(file, &mut self.published)
                    .map_err(|error| io_error("Install the prepared Frames correction", error))?;
                self.file = Some(file);
                self.published_prefix = Some(prefix);
            }
            // Empty segments sync the prefix already written, before the next row.
            self.service_commands(finishing)?;
            // Marks bound future production; they do not certify packet survival.
            constraints.clear();
            constraints.extend(self.lanes.iter().map(|lane| self.constraint(lane, finishing)));
            let written = self.release(&constraints)?;
            if finishing && written && self.lanes.iter().all(|lane| lane.head().is_none() && lane.rows.counts().depth == 0) {
                // All producers have exited. JournalFile::finish syncs the surviving prefix.
                return Ok(());
            }
            if self.disk.elapsed() >= Duration::from_secs(10) {
                self.flush_os()?;
            } else if self.buffered.elapsed() >= Duration::from_secs(1) {
                self.file.as_mut().ok_or_else(|| unavailable("The frames writer is unavailable"))?.flush(Flush::Buffered)?;
                self.buffered = Instant::now();
            }
            if watched.elapsed() >= WATCHDOG_INTERVAL {
                watched = Instant::now();
                self.watch(frequency)?;
            }
            if written {
                let deadline = (watched + WATCHDOG_INTERVAL)
                    .min(self.disk + Duration::from_secs(10))
                    .min(self.buffered + Duration::from_secs(1));
                self.signals.wake.wait(Some(journal_deadline.map_or(deadline, |other| deadline.min(other))));
            }
        }
    }

    fn receive_packets(&mut self) -> Result<(), ProbeError> {
        let mut admitted = Vec::new();
        for (index, lane) in self.lanes.iter_mut().enumerate() {
            let mut available = lane.row_limit.saturating_sub(lane.pending_rows);
            for _ in 0..crate::platform::windows::pipeline::channel::CAPACITY {
                let Ok(packet) = lane.rows.try_recv() else { break; };
                if lane.abandoned && lane.drain == 0 { continue; }
                if lane.abandoned {
                    lane.drain -= 1;
                    if packet.rows.iter().any(|row| lane.cutoff.is_some_and(|cutoff| row.slot >= cutoff)) { continue; }
                }
                if packet.rows.len() > available {
                    return Err(unavailable(super::STAGING_OVERFLOW)
                        .with_kind(crate::platform::windows::ProbeKind::StagingOverflow));
                }
                available -= packet.rows.len();
                admitted.push((index, packet));
            }
        }
        for (index, mut packet) in admitted {
            let id = self.lanes[index].monitor;
            if packet.rows.is_empty() { return Err(unavailable("The frames packet contains no rows")); }
            for media in &packet.media {
                if media.verified.is_none() { return Err(unavailable("The frames packet has unverified media")); }
                // A received packet is the final lossy hop. No earlier/later packet
                // can be used as evidence that this segment's mapping was handled.
                let mapped = packet.rows.iter().filter(|row| row.segment == Some(media.summary.segment));
                if media.index.is_empty() || media.index.len() as u64 != media.summary.frame_count
                    || !mapped.map(|row| (row.slot, row.monitor, row.encoded, row.frame_in_segment, row.frame_id))
                        .eq(media.index.iter().enumerate().map(|(index, row)|
                            (row.slot, id, true, Some(index as u64), row.frame_id))) {
                    return Err(unavailable("The frames packet is missing a verified segment mapping"));
                }
            }
            let mut committed = Vec::new();
            for mut media in packet.media {
                let prepared = media.verified.take().expect("all packet segments were verified before publication");
                let monitor = self.published.iter().position(|monitor| monitor.monitor == id)
                    .ok_or_else(|| unavailable("The frames monitor summary is unavailable"))?;
                let at = self.published[monitor].segments.binary_search_by_key(&media.summary.segment, |item| item.segment)
                    .err().ok_or_else(|| unavailable("The frames segment was already published"))?;
                match prepared.publish(|| self.segment_deadline())? {
                    Some(_) => {
                        self.published[monitor].segments.insert(at, media.summary.clone());
                        if let Some(live) = &packet.live {
                            self.live.get_or_insert_with(|| live.clone());
                            live.record_segment(media.summary.clone()).map_err(|error| io_error("Account the published segment", error))?;
                        }
                        if packet.live.is_some() && media.index.iter().any(|row|
                            row.capture_source != Some(crate::package::metadata::SelectedSourceKind::Elevated)) {
                            committed.push(media);
                        }
                    }
                    None => {
                        let before = media.coverage.as_ref().and_then(|coverage| coverage.before())
                            .ok_or_else(|| unavailable("Revoked video media has no coverage cutoff"))?;
                        let segment = media.summary.segment;
                        for row in packet.rows.iter_mut().filter(|row| row.segment == Some(segment)) {
                            super::segment::withdraw_revoked(std::slice::from_mut(row), before);
                        }
                    }
                }
            }
            let lane = &mut self.lanes[index];
            lane.pending_rows += packet.rows.len();
            lane.current.push_back(AdmittedPacket { rows: packet.rows.into_iter(), media: committed, live: packet.live });
        }
        Ok(())
    }

    fn service_commands(&mut self, finishing: bool) -> Result<(), ProbeError> {
        // Stop can share its final sync only if no intervening row can be appended.
        let mut can_sync = !finishing || self.lanes.iter().any(|lane| !lane.current.is_empty() || !lane.rows.is_empty());
        for _ in 0..crate::platform::windows::pipeline::channel::CAPACITY {
            let Ok(command) = self.flushes.try_recv() else { break; };
            match command {
                JournalCommand::FlushWritten => {
                    if can_sync {
                        self.flush_os()?;
                        can_sync = false;
                    }
                }
                JournalCommand::Withdrawal { id, captured } => {
                    // Include packets already queued before this delivery.
                    self.receive_packets()?;
                    for lane in self.lanes.iter_mut().filter(|lane| lane.monitor == id.monitor) {
                        for packet in &mut lane.current {
                            for row in packet.rows.as_mut_slice().iter_mut()
                                .chain(packet.media.iter_mut().flat_map(|media| media.index.iter_mut())) {
                                if row.frame_id == Some(id) {
                                    row.withdrawn_for_repair = true;
                                }
                            }
                        }
                    }
                    if let (Some(live), Some(prefix)) = (&self.live, self.published_prefix) {
                        live.withdraw_published_prefix(id, captured, prefix.rows);
                    }
                }
            }
        }
        Ok(())
    }

    fn flush_os(&mut self) -> Result<(), ProbeError> {
        self.file.as_mut().ok_or_else(|| unavailable("The frames writer is unavailable"))?.flush(Flush::Os)?;
        self.disk = Instant::now(); self.buffered = self.disk;
        Ok(())
    }

    fn segment_deadline(&mut self) -> Option<Instant> {
        self.receive_admission();
        self.worker.capture_drain_limits(self.limits).segment
    }

    fn receive_admission(&mut self) {
        while let Ok(event) = self.openings.try_recv() {
            let opening = match event {
                FramesAdmission::Recording(opening) | FramesAdmission::Closed(opening) => opening,
                FramesAdmission::Stopped(opening, limits) => {
                    self.limits = limits;
                    opening
                }
            };
            self.opened = Some(opening);
            self.recording = matches!(event, FramesAdmission::Recording(_));
            for lane in &mut self.lanes { lane.watch = None; }
        }
    }

    fn constraint(&self, lane: &MergeLane, finishing: bool) -> Constraint {
        let tag = lane.mark.tag();
        let receipt = SessionTimeUs(lane.mark.receipt.load(Ordering::Acquire));
        // A closed epoch stops constraining until a newer opening: the
        // worker's next row then follows that opening's floor.
        match tag {
            _ if finishing || lane.abandoned => Constraint::Free,
            MarkTag::Exited => Constraint::Free,
            MarkTag::None => Constraint::Floor(self.opened.map_or(SessionTimeUs(i64::MIN), |opened| opened.time)),
            MarkTag::Closed(epoch) => match self.opened {
                Some(opened) if opened.epoch.0 > epoch => Constraint::Floor(opened.time),
                _ => Constraint::ClosedThrough(epoch),
            },
            MarkTag::Open(_) => Constraint::Mark(receipt),
        }
    }

    /// Release lane heads in key order while every monitor's constraint
    /// admits them. Appends execute locally; no second queue can refuse a row.
    fn release(&mut self, constraints: &[Constraint]) -> Result<bool, ProbeError> {
        // Work only on the finite batch admitted before sampling the marks.
        let mut remaining: usize = self.lanes.iter().map(|lane| lane.pending_rows).sum();
        while remaining != 0 {
            // A newly queued head may precede the other lane. Return to intake.
            if self.lanes.iter().any(|lane| lane.current.is_empty() && !lane.rows.is_empty()) {
                return Ok(false);
            }
            let mut next: Option<(usize, RowKey, u64)> = None;
            for (index, lane) in self.lanes.iter_mut().enumerate() {
                let monitor = lane.monitor;
                if let Some(row) = lane.head() {
                    let key = (row.receipt, monitor, row.slot);
                    if next.is_none_or(|(_, best, _)| key < best) {
                        next = Some((index, key, row.admission_epoch.0));
                    }
                }
            }
            let Some((index, key @ (receipt, monitor, _), epoch)) = next else { return Ok(true) };
            // The chosen key is already the minimum of all received heads.
            // FIFO order puts every later row of those lanes behind its head.
            if !self.lanes.iter().zip(constraints).all(|(lane, bound)|
                lane.head().is_some() || bound.admits(lane.monitor, receipt, monitor, epoch)) {
                return Ok(true);
            }
            let row = self.lanes[index].current.front_mut().and_then(|packet| packet.rows.as_mut_slice().first_mut())
                .ok_or_else(|| unavailable("The frames lane head is unavailable"))?;
            // A missing picture may wait behind another monitor's release mark.
            // Encoded rows remain bound to the media already published as a unit.
            if !row.encoded && row.revoked() {
                row.withdraw(slots::Missing::ApprovalSuppressed);
            }
            let flush_after = row.flush_after;
            let mut value = serde_json::to_value(&*row).map_err(|error| io_error("Encode the frame index row", error.into()))?;
            self.file.as_mut().ok_or_else(|| unavailable("The frames writer is unavailable"))?.append_verified(receipt, &mut value)?;
            // The on-disk boundary must survive a later accounting or registration error.
            if flush_after { self.flush_os()?; }
            super::super::repair::count_frame(&value, &mut self.published)
                .map_err(|error| io_error("Account the written frame row", error))?;
            self.published.iter_mut().find(|summary| summary.monitor == monitor)
                .ok_or_else(|| unavailable("The frames monitor summary is unavailable"))?.slots += 1;
            self.lanes[index].released = Some(key);
            self.lanes[index].written(self.file.as_mut().ok_or_else(|| unavailable("The frames writer is unavailable"))?, &mut self.published_prefix)?;
            remaining -= 1;
        }
        Ok(self.lanes.iter().all(|lane| lane.current.is_empty() && lane.rows.counts().depth == 0))
    }

    /// §6.2 row 21: a worker whose mark of the current epoch does not advance
    /// for T, sleep excluded, while the controller records and its rows do not
    /// wait in a full lane, is blocked in a native call. A worker after a pause
    /// boundary (Closing) has no current-epoch mark. Only this owner reports
    /// it, and it never touches the worker's staging.
    fn watch(&mut self, frequency: QpcFrequency) -> Result<(), ProbeError> {
        let now = clock::qpc()?;
        let marks = self.worker.suspend_marks();
        self.receive_admission();
        let recording = self.opened.filter(|_| self.recording);
        for index in 0..self.lanes.len() {
            let lane = &mut self.lanes[index];
            let tag = lane.mark.tag();
            let progress = (tag, SessionTimeUs(lane.mark.receipt.load(Ordering::Acquire)), lane.mark.slot.load(Ordering::Acquire));
            // Nonblocking transport never leaves this producer waiting for
            // lane capacity. A backlog does not excuse a stalled progress mark.
            // An older epoch's mark that was never closed (rows awaited
            // verification at the pause) still constrains, so it is watched.
            let current = recording.is_some_and(|opened| matches!(tag, MarkTag::Open(epoch) if epoch <= opened.epoch.0))
                && !lane.abandoned;
            let restart = Watch { progress, since: AwakeMark { qpc: now, suspends: marks.sequence } };
            let Some(watch) = lane.watch.filter(|watch| current && watch.progress == progress) else {
                lane.watch = current.then_some(restart);
                continue;
            };
            match marks.since(watch.since, now, frequency) {
                AwakeElapsed::Known(elapsed) if elapsed >= self.stall => self.abandon(index),
                AwakeElapsed::Known(_) => {}
                // A suspend without its resume, or more than one suspend, is not measured.
                AwakeElapsed::Unknown => lane.watch = Some(restart),
            }
        }
        Ok(())
    }

    /// Close a blocked worker's lane at its last mark: the rows it holds are
    /// released in order, its later rows are discarded and the other
    /// monitors' rows no longer wait for it.
    fn abandon(&mut self, index: usize) {
        let lane = &mut self.lanes[index];
        lane.abandoned = true;
        self.signals.wake.publish();
        lane.cutoff = Some(lane.mark.slot.load(Ordering::Acquire));
        lane.drain = lane.rows.counts().depth.min(crate::platform::windows::pipeline::channel::CAPACITY);
        let message = format!(
            "monitor={} mark_stall_s={} cutoff_slot={} last_written_slot={:?}; draining bounded survivors",
            lane.monitor.0, self.stall.as_secs(), lane.cutoff.unwrap_or(0), lane.released.map(|key| key.2),
        );
        self.worker.report_fault(FaultReport::attempt(&CaptureError::owned(FailureComponent::Video, MARK_STALLED, None, message)));
    }
}

#[cfg(test)]
pub(in crate::platform::windows) use packet_contract_tests::publish_fixture_rotation;

#[cfg(test)]
mod packet_contract_tests {
    use super::*;
    use crate::protocol::QpcTick;
    use crate::platform::windows::pipeline::{channel, Wake};

    struct Directory(std::path::PathBuf);
    impl Directory {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
            let path = std::env::temp_dir().join(format!("screen-fix-frames-{name}-{}-{nonce}-{}",
                std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir(&path).expect("fixture directory");
            Self(path)
        }
    }
    impl Drop for Directory { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn fixture(name: &str, monitors: usize) -> Result<(Directory, Merge, Vec<channel::Sender<Packet>>), ProbeError> {
        let directory = Directory::new(name);
        let path = directory.0.join("frames.jsonl");
        let wake = Arc::new(Wake::default());
        let (_, openings) = channel::channel(wake.clone());
        let (_, flushes) = channel::channel(wake.clone());
        let mut lanes = Vec::new();
        let mut senders = Vec::new();
        let mut published = Vec::new();
        for id in 1..=monitors {
            let monitor = MonitorId(id as u32);
            let (send, rows) = channel::channel(wake.clone());
            senders.push(send);
            published.push(super::super::empty_summary(monitor, 30, false));
            lanes.push(MergeLane { monitor, rows, mark: Arc::new(Mark::new(wake.clone())), current: VecDeque::new(), pending_rows: 0, row_limit: lane_rows(30).saturating_add(1),
                drain: 0, cutoff: None, released: None, abandoned: false, watch: None });
        }
        let merge = Merge { published_prefix: None, corrections: channel::channel(Default::default()).1, worker: WorkerSession::still_fixture(directory.0.clone()), file: Some(JournalFile::create(StreamId::Frames, path.clone())?),
            path, buffered: Instant::now(), disk: Instant::now(), lanes, openings, flushes, 
            signals: Arc::new(MergeSignals { wake, ..Default::default() }), recording: false, limits: Default::default(), opened: Some(AdmissionBoundary {
                epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) }),
            stall: Duration::from_secs(10), published, live: None };
        Ok((directory, merge, senders))
    }

    pub(in crate::platform::windows) fn publish_fixture_rotation(
        writer: JournalFile, video: &mut Vec<MonitorVideo>, root: &std::path::Path,
        live: &crate::platform::windows::live_repair::Handle,
        original: &std::path::Path, summary: crate::package::metadata::SegmentSummary, rows: Vec<slots::Row>,
    ) -> JournalFile {
        use crate::package::ArtifactKind;
        use crate::platform::windows::mp4;
        let (_directory, mut merge, send) = fixture("rotation-after-split", 1)
            .unwrap_or_else(|error| panic!("{error}"));
        let path = root.join(ArtifactKind::VideoSegment { monitor: summary.monitor, segment: summary.segment }.relative_uri());
        let before = writer.summary();
        let (frames, _input) = Frames::fixture(summary.monitor);
        let mut rows = rows;
        frames.mark_segment_end(rows.iter_mut());
        let packet = |source: &std::path::Path| {
            let timing = rows.iter().map(|row| (row.pts_100ns.unwrap(), row.duration_100ns.unwrap())).collect();
            let verified = mp4::verified_copy(source, path.clone(), summary.segment, timing, summary.geometry.video_size);
            let media = Verifying { summary: summary.clone(), index: rows.clone(), coverage: None, verified: Some(verified) };
            Packet { rows: rows.clone(), media: vec![media], live: Some(live.clone()) }
        };
        merge.file = Some(writer);
        std::mem::swap(&mut merge.published, video);
        send[0].send(packet(original));
        assert!(receive_and_release(&mut merge, &[Constraint::Free]).unwrap_or_else(|error| panic!("{error}")));

        let other = root.join(ArtifactKind::VideoSegment { monitor: summary.monitor, segment: crate::protocol::SegmentId(2) }.relative_uri());
        let published = std::fs::read(&path).unwrap();
        assert_ne!(std::fs::read(&other).unwrap(), published);
        send[0].send(packet(&other));
        let error = merge.receive_packets().err().expect("duplicate segment must fail before publication");
        assert!(error.to_string().contains("already published"));
        assert_eq!(std::fs::read(&path).unwrap(), published);
        std::mem::swap(&mut merge.published, video);
        let writer = merge.file.take().unwrap();
        let after = writer.summary();
        assert_eq!(after.os_flushes, before.os_flushes + 1);
        assert_eq!(after.buffered_flushes, before.buffered_flushes + 1);
        let prefix = writer.flushed_prefix().unwrap();
        assert_eq!(prefix.rows, before.rows + summary.frame_count);
        assert_eq!(merge.published_prefix.map(|p| (p.rows, p.bytes)), Some((prefix.rows, prefix.bytes)));
        writer
    }

    fn packet(monitor: u32, slot: u64, receipt: i64) -> Result<Packet, ProbeError> {
        let at = slots::Timeline::new(SessionTimeUs(0), 30)?.slot(slot)?;
        let mut row = slots::Row::pending(MonitorId(monitor), AdmissionEpoch(1), at,
            SessionTimeUs(receipt), SessionTimeUs(receipt), None, None);
        row.miss(slots::Missing::MonitorMissing);
        row.published_t_us = Some(SessionTimeUs(receipt));
        row.decision_grace_us = Some(0);
        Ok(Packet { rows: vec![row], media: Vec::new(), live: None })
    }

    fn receive_and_release(merge: &mut Merge, constraints: &[Constraint]) -> Result<bool, ProbeError> {
        merge.receive_packets()?;
        merge.release(constraints)
    }

    #[test]
    fn segment_end_is_synced_even_if_accounting_fails_after_append() {
        let (_directory, mut merge, send) = fixture("flush-accounting-error", 1).unwrap_or_else(|e| panic!("{e}"));
        let (frames, _input) = Frames::fixture(MonitorId(1));
        let mut batch = packet(1, 0, 10).unwrap_or_else(|e| panic!("{e}"));
        frames.mark_segment_end(batch.rows.iter_mut());
        send[0].send(batch);
        merge.receive_packets().unwrap_or_else(|e| panic!("{e}"));
        merge.published.clear();
        assert!(merge.release(&[Constraint::Free]).is_err());
        let summary = merge.file.as_ref().unwrap().summary();
        assert_eq!(summary.data_rows, 1);
        assert_eq!(summary.os_flushes, 1);
    }

    #[test]
    fn empty_segment_syncs_the_existing_prefix_before_the_next_row() {
        for (name, finishing) in [("empty-flush-order", false), ("empty-flush-stop", true)] {
            let (_directory, mut merge, send) = fixture(name, 1).unwrap_or_else(|e| panic!("{e}"));
            let (mut frames, _input) = Frames::fixture(MonitorId(1));
            let (commands, receiver) = channel::channel(merge.signals.wake.clone());
            frames.commands = commands;
            merge.flushes = receiver;
            send[0].send(packet(1, 0, 10).unwrap_or_else(|e| panic!("{e}")));
            receive_and_release(&mut merge, &[Constraint::Free]).unwrap_or_else(|e| panic!("{e}"));
            frames.mark_segment_end(std::iter::empty());
            frames.mark_segment_end(std::iter::empty());
            send[0].send(packet(1, 1, 20).unwrap_or_else(|e| panic!("{e}")));
            // Fail accounting on the next append, before the loop can park or finish.
            if finishing { merge.signals.request_finish(); }
            merge.published.clear();
            assert!(merge.merge(&mut JournalGroup::default()).is_err());
            let summary = merge.file.as_ref().unwrap().summary();
            assert_eq!(summary.data_rows, 2);
            assert_eq!(summary.os_flushes, 1);
            assert_eq!(std::fs::read_to_string(&merge.path).unwrap().lines().count(), 1);
        }
    }

    #[test]
    fn segment_flush_follows_its_row_through_merge() {
        let (_directory, mut merge, send) = fixture("flush-prefix", 2).unwrap_or_else(|e| panic!("{e}"));
        let (mut frames, _input) = Frames::fixture(MonitorId(1));
        let mut batch = packet(1, 0, 10).unwrap_or_else(|e| panic!("{e}"));
        frames.mark_segment_end(batch.rows.iter_mut());
        batch.rows[0].withdraw(slots::Missing::SegmentUnverified);
        let mut second = packet(1, 1, 20).unwrap_or_else(|e| panic!("{e}"));
        second.rows[0].verified(crate::protocol::SegmentId(3), 0, 0, 333_333);
        // The last pending sample was suppressed at close. The remaining
        // media is revoked during finalization. Both receipts quantize alike.
        let mut suppressed = packet(1, 2, 20).unwrap_or_else(|e| panic!("{e}")).rows.pop();
        suppressed.as_mut().unwrap().withdraw(slots::Missing::ApprovalSuppressed);
        frames.mark_segment_end(second.rows.iter_mut().chain(suppressed.iter_mut()));
        super::super::segment::withdraw_revoked(&mut second.rows, SessionTimeUs(0));
        assert!(!second.rows[0].flush_after);
        assert!(suppressed.as_ref().unwrap().flush_after);
        batch.rows.extend(second.rows);
        batch.rows.extend(suppressed);
        assert!(serde_json::to_value(&batch.rows[0]).unwrap().get("flush_after").is_none());
        send[0].send(batch);
        let count = |m: &Merge| m.file.as_ref().unwrap().summary().os_flushes;
        let before = count(&merge);
        receive_and_release(&mut merge, &[Constraint::Free, Constraint::Mark(SessionTimeUs(5))]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count(&merge), before);
        merge.release(&[Constraint::Free, Constraint::Mark(SessionTimeUs(15))]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count(&merge), before + 1);
        merge.release(&[Constraint::Free; 2]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(merge.file.as_ref().unwrap().summary().rows, 3);
        assert_eq!(merge.published[0].approval_suppressed, 2);
        assert_eq!(merge.published[0].encoded, 0);
        assert_eq!(count(&merge), before + 2);

        let (commands, receiver) = channel::channel(Default::default());
        frames.commands = commands;
        merge.flushes = receiver;
        frames.mark_segment_end(std::iter::empty());
        merge.service_commands(false).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count(&merge), before + 3);
        let (limited, input) = channel::channel_with_capacity(Default::default(), 1);
        merge.lanes[0].rows = input;
        let mut lost = packet(1, 3, 30).unwrap_or_else(|e| panic!("{e}"));
        frames.mark_segment_end(lost.rows.iter_mut());
        limited.send(lost);
        limited.send(packet(1, 4, 40).unwrap_or_else(|e| panic!("{e}")));
        receive_and_release(&mut merge, &[Constraint::Free; 2]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(merge.lanes[0].rows.counts().evicted, 1);
        assert_eq!(count(&merge), before + 3);
        frames.mark_segment_end(std::iter::empty());
        merge.service_commands(true).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count(&merge), before + 3);
        let closed = merge.file.take().unwrap().finish().unwrap();
        assert_eq!(closed.os_flushes, before + 4);
    }

    #[test]
    fn global_order_refills_between_packets_before_comparing_other_monitor() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("packet-order", 2)?;
            send[0].send(packet(1, 0, 10)?);
            send[0].send(packet(1, 1, 20)?);
            send[1].send(packet(2, 0, 15)?);
            send[1].send(packet(2, 1, 25)?);
            for _ in 0..4 { if receive_and_release(&mut merge, &[Constraint::Free, Constraint::Free])? { break; } }
            merge.file.as_mut().expect("file").readable_prefix()?;
            let text = std::fs::read_to_string(&merge.path).map_err(|error| io_error("Read frames fixture", error))?;
            let rows: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).expect("JSON row")).collect();
            let keys: Vec<_> = rows.iter().filter(|row| row.get("slot").is_some())
                .map(|row| (row["recv_t_us"].as_i64().expect("receipt"), row["monitor"].as_u64().expect("monitor"))).collect();
            assert_eq!(keys, vec![(10, 1), (15, 2), (20, 1), (25, 2)]);
            assert_eq!(merge.published.iter().map(|monitor| monitor.slots).sum::<u64>(), 4);
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }

    #[test]
    fn lost_opening_keeps_the_other_monitors_closed_epoch_bound() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("lost-opening", 2)?;
            merge.opened = None;
            let mut later = packet(2, 0, 20)?;
            later.rows[0].admission_epoch = AdmissionEpoch(2);
            send[1].send(later);
            merge.lanes[0].mark.close(AdmissionEpoch(1));
            merge.receive_packets()?;
            let bounds: Vec<_> = merge.lanes.iter().map(|lane| merge.constraint(lane, false)).collect();
            merge.release(&bounds)?;
            assert!(merge.lanes.iter().filter_map(|lane| lane.released).max().is_none());

            let mut earlier = packet(1, 0, 20)?;
            earlier.rows[0].admission_epoch = AdmissionEpoch(2);
            send[0].send(earlier);
            merge.lanes[0].mark.publish(AdmissionEpoch(2), SessionTimeUs(21), 1);
            merge.receive_packets()?;
            let bounds: Vec<_> = merge.lanes.iter().map(|lane| merge.constraint(lane, false)).collect();
            merge.release(&bounds)?;
            assert_eq!(merge.lanes[0].released, Some((SessionTimeUs(20), MonitorId(1), 0)));
            assert_eq!(merge.lanes.iter().filter_map(|lane| lane.released).max(), Some((SessionTimeUs(20), MonitorId(2), 0)));
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{error}"));
    }

    #[test]
    fn equal_receipts_wait_only_for_unknown_earlier_heads() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("equal-receipts", 2)?;
            let receipt = SessionTimeUs(20);
            let bounds = [Constraint::Mark(receipt), Constraint::Mark(SessionTimeUs(10))];
            send[1].send(packet(2, 0, receipt.0)?);
            receive_and_release(&mut merge, &bounds)?;
            assert!(merge.lanes.iter().filter_map(|lane| lane.released).max().is_none());
            send[0].send(packet(1, 0, receipt.0)?);
            receive_and_release(&mut merge, &bounds)?;
            assert_eq!(merge.lanes.iter().filter_map(|lane| lane.released).max(), Some((receipt, MonitorId(1), 0)));
            assert_eq!(merge.lanes[1].pending_rows, 1);
            merge.release(&[Constraint::Mark(SessionTimeUs(21)), bounds[1]])?;
            assert_eq!(merge.lanes.iter().filter_map(|lane| lane.released).max(), Some((receipt, MonitorId(2), 0)));
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{error}"));
    }

    #[test]
    fn abandon_keeps_only_survivors_before_cutoff_and_reports_actual_last_row() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("abandon-cutoff", 1)?;
            send[0].send(packet(1, 0, 10)?);
            send[0].send(packet(1, 1, 20)?);
            merge.lanes[0].mark.publish(AdmissionEpoch(1), SessionTimeUs(30), 2);
            merge.abandon(0);
            send[0].send(packet(1, 2, 30)?);
            for _ in 0..4 { if receive_and_release(&mut merge, &[Constraint::Free])? { break; } }
            let undelivered = merge.undelivered_frames();
            assert_eq!(merge.published[0].slots, 2);
            assert_eq!(undelivered[0].first_slot, 2);
            assert_eq!(undelivered[0].after_t_us, SessionTimeUs(20));
            assert_eq!(merge.lanes[0].drain, 0);
            assert!(merge.lanes[0].current.is_empty());
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }
    #[test]
    fn interleaved_release_keeps_the_packet_until_its_last_written_row() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("partial-packet", 2)?;
            let mut first = packet(1, 0, 10)?;
            first.rows.extend(packet(1, 1, 30)?.rows);
            send[0].send(first);
            merge.receive_packets()?;
            merge.release(&[Constraint::Free, Constraint::Floor(SessionTimeUs(20))])?;
            assert_eq!(merge.published[0].slots, 1);
            assert_eq!(merge.lanes[0].pending_rows, 1);
            assert_eq!(merge.lanes[0].head().map(|row| row.slot), Some(1));
            merge.release(&[Constraint::Free, Constraint::Free])?;
            assert_eq!(merge.published[0].slots, 2);
            assert!(merge.lanes[0].current.is_empty());
            assert_eq!(merge.lanes[0].pending_rows, 0);
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }

    #[test]
    fn blocked_release_drains_input_and_respects_the_row_budget() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("bounded-pass", 2)?;
            for slot in 0..channel::CAPACITY { send[0].send(packet(1, slot as u64, slot as i64)?); }
            merge.lanes[0].row_limit = channel::CAPACITY;
            let bounds = [Constraint::Free, Constraint::Floor(SessionTimeUs(-1))];
            receive_and_release(&mut merge, &bounds)?;
            assert_eq!(merge.published[0].slots, 0);
            assert_eq!(merge.lanes[0].rows.counts().depth, 0);
            assert_eq!(merge.lanes[0].pending_rows, channel::CAPACITY);
            send[0].send(packet(1, channel::CAPACITY as u64, 20)?);
            let error = receive_and_release(&mut merge, &bounds).expect_err("local row overflow");
            assert!(matches!(error.kind(), crate::platform::windows::ProbeKind::StagingOverflow));
            assert_eq!(merge.lanes[0].pending_rows, channel::CAPACITY);
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }

    #[test]
    fn rejected_append_does_not_increment_written_monitor_counts() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("failed-accounting", 1)?;
            send[0].send(packet(1, 0, 20)?);
            receive_and_release(&mut merge, &[Constraint::Free])?;
            send[0].send(packet(1, 1, 10)?);
            assert!(receive_and_release(&mut merge, &[Constraint::Free]).is_err(), "journal must reject decreasing receipt");
            assert_eq!(merge.published[0].slots, 1);
            assert_eq!(merge.published[0].counters.missing_by_reason.values().sum::<u64>(), 1);
            assert_eq!(merge.lanes[0].released, Some((SessionTimeUs(20), MonitorId(1), 0)));
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }

    #[test]
    fn stop_during_publication_limits_the_next_rename_attempt() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, _send) = fixture("rename-stop", 1)?;
            let (events, receive) = channel::channel(merge.signals.wake.clone());
            merge.openings = receive;
            let opening = merge.opened.unwrap();
            events.send(FramesAdmission::Closed(opening));
            assert_eq!(merge.segment_deadline(), None);
            let deadline = Instant::now();
            let mut limits = crate::platform::windows::pipeline::DrainLimits::default();
            limits.segment = Some(deadline);
            events.send(FramesAdmission::Stopped(opening, limits));
            assert_eq!(merge.segment_deadline(), Some(deadline));
            assert_eq!(merge.segment_deadline(), Some(deadline));
            assert!(!merge.recording);
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }

    #[test]
    fn queued_rows_do_not_hide_a_stalled_nonblocking_producer() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("stall-with-backlog", 1)?;
            let frequency = clock::frequency()?;
            let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: clock::qpc()?, time: SessionTimeUs(0) };
            let (events, receive) = channel::channel(merge.signals.wake.clone());
            merge.openings = receive;
            events.send(FramesAdmission::Recording(opening));
            merge.stall = Duration::ZERO;
            send[0].send(packet(1, 0, 10)?);
            merge.lanes[0].mark.publish(opening.epoch, SessionTimeUs(20), 1);
            merge.watch(frequency)?;
            merge.lanes[0].mark.publish(opening.epoch, SessionTimeUs(25), 1);
            merge.watch(frequency)?;
            assert!(!merge.lanes[0].abandoned, "an advancing receipt releases other lanes even with the same slot");
            events.send(FramesAdmission::Closed(opening));
            merge.watch(frequency)?;
            assert!(!merge.lanes[0].abandoned);
            assert_eq!(merge.opened, Some(opening));
            let next = AdmissionBoundary { epoch: AdmissionEpoch(2), ..opening };
            events.send(FramesAdmission::Recording(next));
            merge.watch(frequency)?;
            merge.watch(frequency)?;
            assert!(merge.lanes[0].abandoned, "a queued row is not producer backpressure");
            Ok(())
        };
        check().unwrap_or_else(|error| panic!("{}", error));
    }

}
