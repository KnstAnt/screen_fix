//! The frames journal merge owner (§6.5): per-monitor lanes merged in
//! (`recv_t_us`, monitor, slot) order.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use super::super::pipeline::channel as fifo;

#[cfg(feature = "dev-log")]
use crate::devlog::devlog;
use crate::{
    CaptureError,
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

type Progress = (fifo::Sender<super::super::context::MediaProgress>, super::super::context::MediaProgress);

/// Video sends a contiguous row prefix before PNG sends its completion.
pub(super) struct Packet {
    pub progress: Option<Progress>,
    pub reply: Option<fifo::Receiver<super::FinishMessage>>,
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

/// A complete progress snapshot is delivered after the corresponding rows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkTag {
    /// No worker has published a mark yet.
    None,
    /// The worker's rows of this epoch below the mark's receipt are in its lane.
    Open(u64),
    /// Every row of this epoch is in the lane and the worker waits for a new opening.
    Closed(u64, Option<AdmissionBoundary>),
    /// The worker has exited: it produces no further rows.
    Exited,
}

type Position = (MarkTag, SessionTimeUs, u64);
const INITIAL: Position = (MarkTag::None, SessionTimeUs(0), 0);

#[derive(Clone)]
pub(super) struct Mark(fifo::Sender<Position>);

impl Mark {
    fn new(wake: Arc<fifo::Wake>) -> (Self, fifo::Receiver<Position>) {
        let (send, receive) = fifo::channel_with_capacity(wake, 1);
        (Self(send), receive)
    }

    pub(super) fn publish(&self, epoch: AdmissionEpoch, receipt: SessionTimeUs, slot: u64) {
        self.0.send((MarkTag::Open(epoch.0), receipt, slot));
    }
    pub(super) fn close(&self, cut: AdmissionBoundary) {
        self.0.send((MarkTag::Closed(cut.epoch.0, Some(cut)), SessionTimeUs(0), 0));
    }
    pub(super) fn exit(&self) { self.0.send((MarkTag::Exited, SessionTimeUs(0), 0)); }
}

/// Per-monitor Video FIFO and the shared journal wake for individual PNG replies.
#[derive(Clone)]
pub(super) struct Lane {
    pub(super) wake: Arc<fifo::Wake>,
    monitor: MonitorId,
    pub(super) rows: crate::platform::windows::pipeline::channel::Sender<Packet>,
    pub(super) mark: Mark,
}

/// The merge order of a frames row: (`recv_t_us`, monitor, slot).
type RowKey = (SessionTimeUs, MonitorId, u64);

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
    pub(in crate::platform::windows) commands: crate::platform::windows::pipeline::channel::Sender<JournalCommand>,
    pub(in crate::platform::windows) corrections: super::super::pipeline::channel::Sender<super::super::live_repair::Prepared>,
    owner: Option<std::sync::mpsc::Receiver<Output>>,
}

impl Frames {
    #[cfg(test)]
    pub(super) fn fixture(monitor: MonitorId) -> (Self, crate::platform::windows::pipeline::channel::Receiver<Packet>) {
        let wake = Arc::new(fifo::Wake::default());
        let (rows, received) = fifo::channel(wake.clone());
        let (flush, _) = crate::platform::windows::pipeline::channel::channel(Arc::new(crate::platform::windows::pipeline::Wake::default()));
        (Self { rotation: super::super::pipeline::channel::channel(Default::default()).0, commands: flush, corrections: super::super::pipeline::channel::channel(Default::default()).0, lanes: vec![Lane { monitor, rows, mark: Mark::new(wake.clone()).0, wake }],
            owner: None }, received)
    }

    /// Start the merge owner and register its opening endpoint with the controller.
    pub(in crate::platform::windows) fn spawn(worker: &WorkerSession, path: std::path::PathBuf, mut journals: JournalGroup,
        policy: &super::super::context::FramePolicy) -> Result<Self, ProbeError> {
        let requested_fps = worker.config().profile().capture_pace().frames_per_second();
        let rotation = journals.connect_rotation();
        let wake = journals.wake.clone();
        let mut lanes = Vec::new();
        let mut merged = Vec::new();
        for selected in worker.config().monitors() {
            let (rows, taken) = crate::platform::windows::pipeline::channel::channel(wake.clone());
            let (mark, updates) = Mark::new(wake.clone());
            lanes.push(Lane { wake: wake.clone(), monitor: selected.id, rows, mark });
            merged.push(MergeLane { monitor: selected.id, rows: taken, updates, mark: INITIAL, current: VecDeque::new(), pending_rows: 0, abandoned: false, watch: None, drain: 0, cutoff: None, released: None });
        }
        let (opening, openings) = crate::platform::windows::pipeline::channel::channel(wake.clone());
        let (flush, flushes) = crate::platform::windows::pipeline::channel::channel(wake.clone());
        #[cfg(feature = "dev-log")]
        {
            opening.classify(&["Recording", "Closed", "Stopped"], |event| match event {
                FramesAdmission::Recording(_) => 0, FramesAdmission::Closed(_) => 1, FramesAdmission::Stopped(..) => 2,
            });
            flush.classify(&["FlushWritten", "Withdrawal"], |command| match command {
                JournalCommand::FlushWritten => 0, JournalCommand::Withdrawal { .. } => 1,
            });
        }
        let (corrections, prepared) = super::super::pipeline::channel::channel(wake.clone());
        let merge = Merge { row_budget: row_budget(requested_fps), withdrawals: Default::default(),
            cleanup_at: Instant::now() + super::super::live_repair::CLEANUP_INTERVAL, bans: Some(policy.connect_bans(wake.clone())), power: Default::default(), published_prefix: None,
            worker: worker.clone(), path, file: None, corrections: prepared, lanes: merged, openings, flushes, wake,
            buffered: Instant::now(), disk: Instant::now(),
            opened: None, recording: false, limits: Default::default(), stall: Duration::from_micros(mark_stall_us(requested_fps)),
            published: worker.config().monitors().iter().map(|selected| super::empty_summary(selected.id, requested_fps, false)).collect(), live: None,
        };
        let (finished, owner) = std::sync::mpsc::sync_channel(1);
        worker.start_package_owner("journals", FailureComponent::Journal, move || {
            merge.worker.bind_correction_input(super::super::controller::CorrectionOwner::History);
            let output = merge.run(&mut journals);
            let _ = finished.send(output);
            journals.finish();
        })
            .map_err(|error| io_error("Start the frames merge owner", error))?;
        let frames = Self { rotation, lanes, commands: flush, corrections, owner: Some(owner) };
        worker.register_frames(opening)?;
        Ok(frames)
    }

    pub(in crate::platform::windows) fn producer(&self, monitor: MonitorId) -> Result<Self, ProbeError> {
        Ok(Self { rotation: self.rotation.clone(), lanes: vec![self.lane(monitor)?.clone()],
            commands: self.commands.clone(), corrections: self.corrections.clone(), owner: None })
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
        for lane in &self.lanes { lane.rows.close(); }
        let owner = self.owner.take().ok_or_else(|| unavailable("The frames merge owner is unavailable"))?;
        owner.recv().map_err(|_| unavailable("The frames merge owner terminated unexpectedly"))
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            for lane in &self.lanes { lane.rows.close(); }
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
    updates: fifo::Receiver<Position>,
    mark: Position,
    /// Admitted operations awaiting publication, ordered append or registration.
    current: VecDeque<AdmittedPacket>,
    pending_rows: usize,
    drain: usize,
    cutoff: Option<u64>,
    released: Option<RowKey>,
    /// Row 21 was reported: later rows of this worker are discarded.
    abandoned: bool,
    watch: Option<Watch>,
}

struct AdmittedPacket {
    reply: Option<fifo::Receiver<super::FinishMessage>>,
    progress: Option<Progress>,
    rows: std::vec::IntoIter<slots::Row>,
    media: Vec<Verifying>,
    live: Option<crate::platform::windows::live_repair::Handle>,
}

impl MergeLane {
    // Only the front operation can have written rows still held for registration.
    fn held_rows(&self) -> usize {
        self.pending_rows + self.current.front().into_iter()
            .flat_map(|p| p.media.iter()).map(|m| m.index.len()).sum::<usize>()
    }

    fn head(&self) -> Option<&slots::Row> { self.current.front()?.rows.as_slice().first() }

    fn written(&mut self, file: &mut JournalFile, published: &mut Option<crate::package::journal::ReadablePrefix>) -> Result<(), ProbeError> {
        let packet = self.current.front_mut().ok_or_else(|| unavailable("The admitted frames packet is unavailable"))?;
        let row = packet.rows.next().ok_or_else(|| unavailable("The admitted frames row is unavailable"))?;
        let synced = row.flush_after;
        self.pending_rows -= 1;
        if row.encoded && let Some(media) = packet.media.iter_mut().find(|media| row.segment == Some(media.summary.segment)) {
            // Only already written rows belong to the correction index.
            media.index.push(row);
        }
        if packet.rows.len() == 0 {
            let packet = self.current.pop_front().expect("the admitted packet is current");
            if let Some(live) = packet.live && !packet.media.is_empty() {
                let prefix = if synced { file.flushed_prefix()? } else { file.readable_prefix()? };
                let segments = packet.media.iter().map(|media| (&media.summary, media.index.as_slice()));
                if published.is_some_and(|prior| prior.rows > prefix.rows || prior.bytes > prefix.bytes) {
                    return Err(unavailable("The published Frames prefix regressed"));
                }
                #[cfg(feature = "dev-log")]
                let registration = Instant::now();
                live.register_written_video(segments, file.rewrite_version(), prefix)?;
                #[cfg(feature = "dev-log")]
                for media in &packet.media {
                    crate::devlog::devlog!("mp4", "phase=prefix_registered monitor={} segment={} rows={} bytes={} synced={} packet_registration_us={}",
                        media.summary.monitor.0, media.summary.segment.0, prefix.rows, prefix.bytes, synced, registration.elapsed().as_micros());
                }
                *published = Some(prefix);
            }
            if let Some((owner, progress)) = packet.progress { owner.send(progress); }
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

fn row_budget(requested_fps: u32) -> usize {
    super::capacity_for(encoder::max_effective_fps(requested_fps)).staged_slots as usize
}

struct Merge {
    row_budget: usize,
    // Commands and packets arrive on distinct FIFOs. A source may be reused
    // across rotations, so consuming its first packet cannot retire the mark.
    withdrawals: super::super::live_repair::Withdrawals,
    cleanup_at: Instant,
    bans: Option<super::super::context::MediaBans>,
    power: super::super::controller::PowerState,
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
    wake: Arc<fifo::Wake>,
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
        self.wake.bind();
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
        #[cfg(feature = "dev-log")]
        crate::devlog::batch(|batch| {
            devlog!(batch; "frames", "transport openings={:?} flushes={:?}", self.openings.counts(), self.flushes.counts());
            for op in self.openings.operation_counts() { devlog!(batch; "fifo", "frames_admission={op:?}"); }
            for op in self.flushes.operation_counts() { devlog!(batch; "fifo", "frames_command={op:?}"); }
            devlog!(batch; "frames", "transport corrections={:?}", self.corrections.counts());
            for lane in &self.lanes {
                devlog!(batch; "frames", "transport monitor={} packets={:?} last_written={:?}", lane.monitor.0, lane.rows.counts(), lane.released);
            }
        });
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
            self.wake.take();
            let journal_deadline = journals.service();
            // Control precedes rows in this owner. An enqueue is not an ACK.
            self.receive_admission();
            let finishing = self.lanes.iter().all(|lane| lane.rows.is_closed());
            if let Ok(job) = self.corrections.try_recv() {
                let file = self.file.take().ok_or_else(|| unavailable("The frames writer is unavailable"))?;
                let (file, prefix) = job.apply(file, &mut self.published)
                    .map_err(|error| io_error("Install the prepared Frames correction", error))?;
                self.file = Some(file);
                self.published_prefix = Some(prefix);
            }
            // Empty segments sync the prefix already written, before the next row.
            self.receive_packets(finishing)?;
            // Marks bound future production; they do not certify packet survival.
            constraints.clear();
            constraints.extend(self.lanes.iter().map(|lane| self.constraint(lane, finishing)));
            let written = self.release(&constraints)?;
            if finishing && written && self.lanes.iter().all(|lane| lane.head().is_none() && lane.rows.depth() == 0) {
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
            // Release or a cancelled finish may have reopened intake without
            // another send. A full, blocked lane alone must not cause polling.
            if written && !self.lanes.iter().any(|lane| !lane.rows.is_empty() && lane.held_rows() < self.row_budget) {
                let deadline = (watched + WATCHDOG_INTERVAL)
                    .min(self.disk + Duration::from_secs(10))
                    .min(self.buffered + Duration::from_secs(1));
                self.wake.wait(Some(journal_deadline.map_or(deadline, |other| deadline.min(other))));
            }
        }
    }

    fn receive_packets(&mut self, finishing: bool) -> Result<(), ProbeError> {
        // Sample before consuming the lane. A newer mark cannot release another
        // monitor past a packet which was not yet visible to this pass.
        for lane in &mut self.lanes {
            if let Ok(position) = lane.updates.try_recv() { lane.mark = position; }
        }
        self.service_commands(finishing)?;
        for index in 0..self.lanes.len() {
            for _ in 0..fifo::CAPACITY {
                let lane = &mut self.lanes[index];
                // Admit a whole prefix, even if its tail crosses the row threshold.
                if lane.held_rows() >= self.row_budget { break; }
                let Ok(packet) = lane.rows.try_recv() else { break };
                if lane.abandoned {
                    if lane.drain == 0 { continue; }
                    lane.drain -= 1;
                    if packet.rows.iter().any(|row| lane.cutoff.is_some_and(|cutoff| row.slot >= cutoff)) { continue; }
                }
                if packet.rows.is_empty() { return Err(unavailable("The frames packet contains no rows")); }
                let mut packet = AdmittedPacket { rows: packet.rows.into_iter(), media: packet.media,
                    reply: packet.reply, live: packet.live, progress: packet.progress };
                self.publish_media(index, &mut packet, finishing)?;
                let lane = &mut self.lanes[index];
                lane.pending_rows += packet.rows.len();
                lane.current.push_back(packet);
                #[cfg(feature = "dev-log")]
                if lane.held_rows() >= self.row_budget {
                    devlog!("mp4", "phase=frames_budget monitor={} held={} limit={} operations={} queued={}",
                        lane.monitor.0, lane.held_rows(), self.row_budget, lane.current.len(), lane.rows.depth());
                }
            }
            // All admitted parts can publish, even behind a blocked RowKey.
            // Their replies share the journal wake and consume no row FIFO slots.
            let mut pos = 0;
            while pos < self.lanes[index].current.len() {
                let lane = &mut self.lanes[index];
                let Some(reply) = lane.current[pos].reply.as_mut() else { pos += 1; continue };
                let (result, reports, probes) = match reply.try_recv() {
                    Ok(message) => message,
                    Err(_) if reply.is_drained() => {
                        let lost = lane.current.remove(pos).unwrap();
                        lane.pending_rows -= lost.rows.len();
                        #[cfg(feature = "dev-log")]
                        devlog!("mp4", "phase=frames_reply_lost monitor={} segment={} rows={}",
                            lane.monitor.0, lost.media[0].summary.segment.0, lost.rows.len());
                        continue;
                    }
                    Err(_) => { pos += 1; continue; }
                };
                let mut packet = lane.current.remove(pos).unwrap();
                packet.reply = None;
                let id = lane.monitor;
                let segment = packet.media[0].summary.segment;
                let result = match result {
                    Ok(Some(part)) => part.for_recording(|| self.segment_deadline()),
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                };
                let mapped = packet.rows.as_mut_slice().iter_mut().filter(|row| row.segment == Some(segment));
                match result {
                    Ok(Some(verified)) => {
                        let media = &mut packet.media[0];
                        for (row, &(pts, duration)) in mapped.zip(&verified.timing.timing) {
                            row.container_timing(media.summary.common_start_us, pts, duration)
                                .map_err(|e| io_error("Read segment interval", e))?;
                        }
                        media.summary.local_end_100ns = verified.timing.local_end_100ns;
                        media.summary.published_bytes = Some(verified.timing.bytes);
                        media.verified = Some(verified);
                    }
                    outcome => {
                        packet.media.remove(0);
                        for row in mapped {
                            row.withdraw(if outcome.is_err() { slots::Missing::SegmentUnverified }
                                else { slots::Missing::ApprovalSuppressed });
                        }
                        if let Err(error) = outcome {
                            probes.close();
                            if error.kind() == super::ProbeKind::PublicationDeadline ||
                                self.segment_deadline().is_some_and(|end| Instant::now() >= end) {
                                self.worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Video)));
                            }
                            if let Some(summary) = self.published.iter_mut().find(|m| m.monitor == id && !m.unavailable) {
                                summary.unavailable = true;
                                let failure = super::Failure::new(FailureComponent::Video, error.stage,
                                    error.source.as_ref().map(|source| source.code().0));
                                let entry = self.worker.video_failure(id, failure, None);
                                super::RecordingReport::Video(entry).submit(&self.worker, reports.as_ref());
                            }
                        }
                    }
                }
                self.publish_media(index, &mut packet, finishing)?;
                self.lanes[index].current.insert(pos, packet);
                pos += 1;
            }
            let lane = &mut self.lanes[index];
            if lane.rows.is_empty() && !lane.current.iter().any(|p| p.reply.is_some())
                && let MarkTag::Closed(_, cut) = &mut lane.mark.0 && let Some(boundary) = cut.take() {
                self.worker.segment_closed_at_pause(boundary, lane.monitor, Instant::now());
                self.worker.finish_pause(boundary, super::super::controller::PauseProducer::Video(lane.monitor));
            }
        }
        if Instant::now() >= self.cleanup_at {
            let period = super::super::live_repair::CLEANUP_INTERVAL;
            if let Some(origin) = self.worker.attempt_origin() {
                let now = origin.time(clock::qpc()?)?;
                self.withdrawals.expire(super::super::live_repair::cleanup_before(now));
            }
            self.cleanup_at = Instant::now() + period;
        }
        self.service_commands(finishing)
    }

    fn publish_media(&mut self, index: usize, packet: &mut AdmittedPacket, finishing: bool) -> Result<(), ProbeError> {
        let id = self.lanes[index].monitor;
        for row in packet.rows.as_mut_slice() {
            if !row.encoded || packet.reply.is_some() {
                row.withdrawn_for_repair |= row.frame_id.is_some_and(|id| self.withdrawals.contains(id));
            }
        }
        if packet.reply.is_some() { return Ok(()); }
        for media in &packet.media {
            // A received packet is the final lossy hop. No earlier/later packet
            // can be used as evidence that this segment's mapping was handled.
            let mapped = packet.rows.as_slice().iter().filter(|row| row.segment == Some(media.summary.segment));
            if media.summary.frame_count == 0
                || media.verified.as_ref().is_none_or(|v| v.timing.timing.len() as u64 != media.summary.frame_count)
                || !mapped.map(|row| (row.monitor, row.encoded, row.frame_in_segment))
                .eq((0..media.summary.frame_count).map(|index| (id, true, Some(index)))) {
                return Err(unavailable("The frames packet is missing a verified segment mapping"));
            }
        }
        for mut media in std::mem::take(&mut packet.media) {
            let prepared = media.verified.take().expect("all packet segments were verified before publication");
            let monitor = self.published.iter().position(|monitor| monitor.monitor == id)
                .ok_or_else(|| unavailable("The frames monitor summary is unavailable"))?;
            let at = self.published[monitor].segments.binary_search_by_key(&media.summary.segment, |item| item.segment)
                .err().ok_or_else(|| unavailable("The frames segment was already published"))?;
            #[cfg(feature = "dev-log")]
            let publication = Instant::now();
            self.service_commands(finishing)?;
            let mut any = false;
            let mut all = true;
            let bans = self.bans.as_mut().map(|policy| policy.latest());
            for row in packet.rows.as_mut_slice().iter_mut().filter(|row| row.segment == Some(media.summary.segment)) {
                if let Some(bans) = bans {
                    row.prohibited_use |= row.prohibited(bans).map_err(|e| io_error("Check MP4 interval", e))?;
                }
                row.withdrawn_for_repair |= row.frame_id.is_some_and(|id| self.withdrawals.contains(id));
                let rejected = row.withdrawn_for_repair || row.prohibited_use;
                any |= rejected;
                all &= rejected;
            }
            let result = if all {
                prepared.discard()
            } else if any {
                // Keep the verified part as input to the existing correction owner.
                media.summary.published_bytes = None;
                Ok(Some(prepared.timing))
            } else {
                prepared.publish(|| self.segment_deadline())
            };
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("mp4", "phase=publication monitor={} segment={} epoch={:?} elapsed_us={} result={}",
                id.0, media.summary.segment.0, media.summary.encoding.as_ref().map(|codec| codec.admission_epoch.0),
                publication.elapsed().as_micros(), match &result { Ok(Some(_)) if media.summary.published_bytes.is_none() => "pending_repair", Ok(Some(_)) => "published", Ok(None) => "revoked", Err(error) => error.stage });
            match result? {
                Some(_) => {
                    self.published[monitor].segments.insert(at, media.summary.clone());
                    if let Some(live) = &packet.live {
                        self.live.get_or_insert_with(|| live.clone());
                        live.record_segment(media.summary.clone()).map_err(|error| io_error("Account the published segment", error))?;
                    }
                    if packet.live.is_some() {
                        packet.media.push(media);
                    }
                }
                None => {
                    let segment = media.summary.segment;
                    for row in packet.rows.as_mut_slice().iter_mut().filter(|row| row.segment == Some(segment)) {
                        super::segment::withdraw_revoked(std::slice::from_mut(row));
                    }
                }
            }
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
                    self.withdrawals.insert(id, captured);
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
        let (tag, receipt, _) = lane.mark;
        // A closed epoch stops constraining until a newer opening: the
        // worker's next row then follows that opening's floor.
        match tag {
            _ if finishing || lane.abandoned => Constraint::Free,
            MarkTag::Exited => Constraint::Free,
            MarkTag::None => Constraint::Floor(self.opened.map_or(SessionTimeUs(i64::MIN), |opened| opened.time)),
            MarkTag::Closed(epoch, _) => match self.opened {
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
            // A pending head still bounds the other monitors in receipt order.
            if self.lanes[index].current.front().is_some_and(|p| p.reply.is_some()) { return Ok(true); }
            let row = self.lanes[index].current.front_mut().and_then(|packet| packet.rows.as_mut_slice().first_mut())
                .ok_or_else(|| unavailable("The frames lane head is unavailable"))?;
            if row.published_t_us.is_none() && let Some(origin) = self.worker.attempt_origin() {
                row.published_t_us = Some(origin.time(clock::qpc()?)?);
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
        Ok(self.lanes.iter().all(|lane| lane.current.is_empty() && lane.rows.depth() == 0))
    }

    /// §6.2 row 21: a worker whose mark of the current epoch does not advance
    /// for T, sleep excluded, while the controller records is considered stalled. A worker after a pause
    /// boundary (Closing) has no current-epoch mark. Only this owner reports
    /// it, and it never touches the worker's staging.
    fn watch(&mut self, frequency: QpcFrequency) -> Result<(), ProbeError> {
        let now = clock::qpc()?;
        let marks = self.worker.power().frames.receive(&mut self.power);
        self.receive_admission();
        let recording = self.opened.filter(|_| self.recording);
        for index in 0..self.lanes.len() {
            let lane = &mut self.lanes[index];
            let progress = lane.mark;
            let tag = progress.0;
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
        self.wake.publish();
        lane.cutoff = Some(lane.mark.2);
        lane.drain = lane.rows.depth().min(crate::platform::windows::pipeline::channel::CAPACITY);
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
pub(super) mod packet_contract_tests {
    mod reply_tests { include!("frames_reply_tests.rs"); }
    use super::*;
    use crate::protocol::QpcTick;
    use crate::platform::windows::pipeline::{channel, Wake};

    pub(in super::super) struct Directory(pub(in super::super) std::path::PathBuf);
    impl Directory {
        pub(in super::super) fn new(name: &str) -> Self {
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
            lanes.push(MergeLane { monitor, rows, updates: Mark::new(wake.clone()).1, mark: INITIAL, current: VecDeque::new(), pending_rows: 0,
                drain: 0, cutoff: None, released: None, abandoned: false, watch: None });
        }
        let merge = Merge { row_budget: row_budget(30), withdrawals: Default::default(),
            cleanup_at: Instant::now() + crate::platform::windows::live_repair::CLEANUP_INTERVAL, bans: None, power: Default::default(), published_prefix: None, corrections: channel::channel(Default::default()).1, worker: WorkerSession::still_fixture(directory.0.clone()), file: Some(JournalFile::create(StreamId::Frames, path.clone())?),
            path, buffered: Instant::now(), disk: Instant::now(), lanes, openings, flushes, 
            wake, recording: false, limits: Default::default(), opened: Some(AdmissionBoundary {
                epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) }),
            stall: Duration::from_secs(10), published, live: None };
        Ok((directory, merge, senders))
    }

    pub(in super::super) fn publish_recovery(input: channel::Receiver<Packet>) -> Vec<slots::Row> {
        let (_directory, mut merge, _) = fixture("encoder-restart", 1).unwrap_or_else(|e| panic!("{e}"));
        merge.lanes[0].rows = input;
        merge.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
        let rows = merge.lanes[0].current.iter().flat_map(|packet| packet.rows.as_slice().iter().cloned()).collect();
        assert!(merge.release(&[Constraint::Free]).unwrap_or_else(|e| panic!("{e}")));
        let segments = &merge.published[0].segments;
        assert_eq!(segments.len(), 2);
        for segment in segments {
            assert!(segment.published_bytes.unwrap_or_default() > 0);
        }
        rows
    }

    pub(in crate::platform::windows) fn publish_fixture_rotation(
        writer: JournalFile, video: &mut Vec<MonitorVideo>, root: &std::path::Path,
        live: &crate::platform::windows::live_repair::Handle,
        original: &std::path::Path, summary: crate::package::metadata::SegmentSummary, rows: Vec<slots::Row>, pending: bool,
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
            let media = Verifying { summary: summary.clone(), index: Vec::new(), verified: Some(verified) };
            Packet { progress: None, reply: None, rows: rows.clone(), media: vec![media], live: Some(live.clone()) }
        };
        merge.file = Some(writer);
        std::mem::swap(&mut merge.published, video);
        // Two unresolved rotations must leave the journal and files untouched.
        let (_dir, mut blocked, send_pending) = fixture("pending-rotations", 1).unwrap_or_else(|e| panic!("{e}"));
        let mut replies = Vec::new();
        for number in [1, 2] {
            let mut description = summary.clone();
            description.segment = crate::protocol::SegmentId(number);
            let mut mapping = rows.clone();
            for row in &mut mapping { row.segment = Some(description.segment); }
            let (send_reply, reply) = fifo::channel_with_capacity(blocked.wake.clone(), 1);
            replies.push(send_reply);
            send_pending[0].send(Packet { progress: None, reply: Some(reply), rows: mapping,
                media: vec![Verifying { summary: description, index: Vec::new(), verified: None }], live: None });
        }
        assert!(receive_and_release(&mut blocked, &[Constraint::Free]).unwrap_or_else(|e| panic!("{e}")));
        assert_eq!(blocked.lanes[0].current.len(), 2);
        let boundary = blocked.opened.unwrap();
        blocked.lanes[0].mark.0 = MarkTag::Closed(boundary.epoch.0, Some(boundary));
        blocked.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(blocked.lanes[0].mark.0, MarkTag::Closed(_, Some(_))));
        assert!(blocked.published.iter().all(|m| m.segments.is_empty()));
        let count = blocked.lanes[0].pending_rows;
        let (probes, _input) = channel::channel(Default::default());
        replies.pop().unwrap().send((Ok(None), None, probes));
        blocked.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(blocked.lanes[0].pending_rows, count);
        assert!(blocked.lanes[0].current[0].reply.is_some());
        assert_eq!(blocked.lanes[0].current[0].media[0].summary.segment, crate::protocol::SegmentId(1));
        assert!(blocked.lanes[0].current[1].reply.is_none());
        assert!(blocked.lanes[0].current[1].media.is_empty());
        assert!(blocked.lanes[0].current[1].rows.as_slice().iter().all(|row| !row.encoded));
        drop(send_pending);
        blocked.receive_packets(true).unwrap_or_else(|e| panic!("{e}"));
        assert!(blocked.lanes[0].current[0].reply.is_some());
        drop(replies);
        blocked.receive_packets(true).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(blocked.lanes[0].current.len(), 1);
        let first = packet(original);
        assert!(first.media[0].index.is_empty());
        send[0].send(first);
        assert!(receive_and_release(&mut merge, &[Constraint::Free]).unwrap_or_else(|error| panic!("{error}")));

        let other = root.join(ArtifactKind::VideoSegment { monitor: summary.monitor, segment: crate::protocol::SegmentId(2) }.relative_uri());
        let published = std::fs::read(&path).unwrap();
        let identical = published == std::fs::read(original).unwrap();
        println!("PERF_LAST phase=mp4_rotation fps={} segment={} pending={pending} expected_identical=true actual_identical={identical}",
            summary.encoding.as_ref().unwrap().fps, summary.segment.0);
        assert!(identical);
        assert_ne!(std::fs::read(&other).unwrap(), published);
        send[0].send(packet(&other));
        let error = merge.receive_packets(false).err().expect("duplicate segment must fail before publication");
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
        Ok(Packet { progress: None, reply: None, rows: vec![row], media: Vec::new(), live: None })
    }

    fn receive_and_release(merge: &mut Merge, constraints: &[Constraint]) -> Result<bool, ProbeError> {
        merge.receive_packets(false)?;
        merge.release(constraints)
    }

    #[test]
    fn latest_mark_keeps_receipt_slot_and_epoch_together() {
        let (mark, mut input) = Mark::new(Default::default());
        mark.publish(AdmissionEpoch(1), SessionTimeUs(20), 8);
        mark.close(AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(20), time: SessionTimeUs(20) });
        mark.publish(AdmissionEpoch(2), SessionTimeUs(30), 0);
        assert!(matches!(input.try_recv(), Ok((MarkTag::Open(2), SessionTimeUs(30), 0))));
        mark.exit();
        assert!(matches!(input.try_recv(), Ok((MarkTag::Exited, _, _))));
    }

    #[test]
    fn queued_repeat_across_rotation_is_withdrawn_in_both_segments() {
        use crate::protocol::SegmentId;
        let (_directory, mut merge, send) = fixture("repeat-withdrawal", 1).unwrap_or_else(|e| panic!("{e}"));
        let (commands, receiver) = channel::channel(Default::default());
        merge.flushes = receiver;
        let source = crate::platform::windows::live_repair::tests::frame(1, 0);
        let next = crate::platform::windows::live_repair::tests::frame(2, 66_666);
        let timeline = slots::Timeline::new(SessionTimeUs(0), 30).unwrap_or_else(|e| panic!("{e}"));
        // The withdrawal can precede both packets, including the repeat.
        commands.send(JournalCommand::Withdrawal { id: source.id, captured: source.source_t_us });
        merge.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
        assert!(merge.lanes[0].current.is_empty());
        merge.cleanup_at = Instant::now();
        // Each closed part supplies its own complete mapping before MP4 verification.
        let mut replies = Vec::new();
        for (segment, range) in [(SegmentId(1), 0..1), (SegmentId(2), 1..3)] {
            let mut rows = Vec::new();
            for (local, index) in range.enumerate() {
                let metadata = if index == 2 { &next } else { &source };
                let slot = timeline.slot(index).unwrap_or_else(|e| panic!("{e}"));
                let mut row = slots::Row::pending(MonitorId(1), AdmissionEpoch(1), slot, slot.end, slot.end,
                    Some(slots::Source { metadata, change: Some(1.0), repeated: index == 1 }), Some(false));
                row.verified(segment, local as u64, local as i64 * 333_333, 333_333);
                rows.push(row);
            }
            let mut summary = crate::platform::windows::live_repair::tests::handoff_summary(&source, segment);
            summary.frame_count = rows.len() as u64;
            summary.common_start_us = rows[0].pts_us;
            summary.local_end_100ns = 0;
            summary.published_bytes = None;
            let encoding = summary.encoding.as_mut().unwrap();
            encoding.fps = 30;
            encoding.capacity.segment_pictures = 2;
            encoding.capacity.staged_slots = 3;
            let (send_reply, reply) = fifo::channel_with_capacity(merge.wake.clone(), 1);
            replies.push(send_reply);
            send[0].send(Packet { progress: None, reply: Some(reply), rows,
                media: vec![Verifying { summary, index: Vec::new(), verified: None }], live: None });
        }
        merge.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
        let packets = &merge.lanes[0].current;
        assert_eq!(packets.len(), 2);
        let rows: Vec<_> = packets.iter().flat_map(|packet| packet.rows.as_slice()).collect();
        assert_eq!(rows.len(), 3);
        for (index, row) in rows.iter().enumerate() {
            println!("PERF_LAST phase=rotation_repeat slot={index} expected={} actual={}", index < 2, row.withdrawn_for_repair);
            assert_eq!(row.segment, Some(SegmentId(if index == 0 { 1 } else { 2 })));
            assert_eq!(row.repeated, Some(index == 1));
            assert_eq!(row.withdrawn_for_repair, index < 2);
            assert_eq!(row.frame_id, Some(if index < 2 { source.id } else { next.id }));
        }
    }

    #[test]
    fn segment_end_is_synced_even_if_accounting_fails_after_append() {
        let (_directory, mut merge, send) = fixture("flush-accounting-error", 1).unwrap_or_else(|e| panic!("{e}"));
        let (frames, _input) = Frames::fixture(MonitorId(1));
        let mut batch = packet(1, 0, 10).unwrap_or_else(|e| panic!("{e}"));
        frames.mark_segment_end(batch.rows.iter_mut());
        send[0].send(batch);
        merge.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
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
            let (commands, receiver) = channel::channel(merge.wake.clone());
            frames.commands = commands;
            merge.flushes = receiver;
            send[0].send(packet(1, 0, 10).unwrap_or_else(|e| panic!("{e}")));
            receive_and_release(&mut merge, &[Constraint::Free]).unwrap_or_else(|e| panic!("{e}"));
            frames.mark_segment_end(std::iter::empty());
            frames.mark_segment_end(std::iter::empty());
            send[0].send(packet(1, 1, 20).unwrap_or_else(|e| panic!("{e}")));
            // Fail accounting on the next append, before the loop can park or finish.
            if finishing { send[0].close(); }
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
        super::super::segment::withdraw_revoked(&mut second.rows);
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
        merge.receive_packets(false).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count(&merge), before + 3);
        let (limited, input) = channel::channel_with_capacity(Default::default(), 1);
        merge.lanes[0].rows = input;
        let mut lost = packet(1, 3, 30).unwrap_or_else(|e| panic!("{e}"));
        frames.mark_segment_end(lost.rows.iter_mut());
        limited.send(lost);
        limited.send(packet(1, 4, 40).unwrap_or_else(|e| panic!("{e}")));
        receive_and_release(&mut merge, &[Constraint::Free; 2]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(merge.lanes[0].rows.depth(), 0);
        #[cfg(feature = "dev-log")]
        assert_eq!(merge.lanes[0].rows.counts().evicted, 1);
        assert_eq!(count(&merge), before + 3);
        frames.mark_segment_end(std::iter::empty());
        merge.receive_packets(true).unwrap_or_else(|e| panic!("{e}"));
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
            merge.lanes[0].mark = (MarkTag::Closed(1, None), SessionTimeUs(0), 0);
            merge.receive_packets(false)?;
            let bounds: Vec<_> = merge.lanes.iter().map(|lane| merge.constraint(lane, false)).collect();
            merge.release(&bounds)?;
            assert!(merge.lanes.iter().filter_map(|lane| lane.released).max().is_none());

            let mut earlier = packet(1, 0, 20)?;
            earlier.rows[0].admission_epoch = AdmissionEpoch(2);
            send[0].send(earlier);
            merge.lanes[0].mark = (MarkTag::Open(AdmissionEpoch(2).0), SessionTimeUs(21), 1);
            merge.receive_packets(false)?;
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
            merge.lanes[0].mark = (MarkTag::Open(AdmissionEpoch(1).0), SessionTimeUs(30), 2);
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
            merge.receive_packets(false)?;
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
    fn blocked_release_preserves_admitted_packets_across_transport_capacity() {
        let check = || -> Result<(), ProbeError> {
            let (_directory, mut merge, send) = fixture("bounded-pass", 2)?;
            for slot in 0..channel::CAPACITY { send[0].send(packet(1, slot as u64, slot as i64)?); }
            let bounds = [Constraint::Free, Constraint::Floor(SessionTimeUs(-1))];
            receive_and_release(&mut merge, &bounds)?;
            assert_eq!(merge.published[0].slots, 0);
            assert_eq!(merge.lanes[0].rows.counts().depth, 0);
            assert_eq!(merge.lanes[0].pending_rows, channel::CAPACITY);
            send[0].send(packet(1, channel::CAPACITY as u64, 20)?);
            receive_and_release(&mut merge, &bounds)?;
            assert_eq!(merge.lanes[0].head().unwrap().slot, 0);
            assert_eq!(merge.lanes[0].current.back().unwrap().rows.as_slice()[0].slot, channel::CAPACITY as u64);
            assert_eq!(merge.lanes[0].pending_rows, channel::CAPACITY + 1);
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
            let (events, receive) = channel::channel(merge.wake.clone());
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
            let (events, receive) = channel::channel(merge.wake.clone());
            merge.openings = receive;
            events.send(FramesAdmission::Recording(opening));
            merge.stall = Duration::ZERO;
            send[0].send(packet(1, 0, 10)?);
            merge.lanes[0].mark = (MarkTag::Open(opening.epoch.0), SessionTimeUs(20), 1);
            merge.watch(frequency)?;
            merge.lanes[0].mark = (MarkTag::Open(opening.epoch.0), SessionTimeUs(25), 1);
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
