//! CPU still owner. Metadata, measurements and packed images arrive in capture order.
use std::{collections::HashMap, sync::Arc, time::Instant};
use crate::{capture::frame::FrameMetadata, package::metadata::MonitorCapture,
    protocol::{FrameId, MonitorId, SessionTimeUs}, session::AdmissionBoundary};
use super::{controller::{StillDrainUpdate, WorkerSession}, context::{FramePolicy, MediaSnapshot}, native::{FrameHistory, NativeFrame},
    pipeline::{channel, DrainLimits}, readback, still_png, still_time::Interval, stills::{self, Stills}, ProbeError};

use crate::protocol::{AdmissionEpoch, ClockOrigin, GeometryId, QpcTick};

#[derive(Clone)]
pub(super) struct Input {
    pub frames: channel::Sender<Message>,
    pub commands: channel::Sender<Command>,
}

pub(super) struct Inboxes {
    pub frames: channel::Receiver<Message>,
    pub commands: channel::Receiver<Command>,
}

pub(super) fn inputs(wake: Arc<super::pipeline::Wake>) -> (Input, Inboxes) {
    let (frames, media) = channel::channel(wake.clone());
    let (commands, control) = channel::channel(wake);
    #[cfg(feature = "dev-log")]
    {
        frames.classify(&["Frame", "Change", "Still"], |frame| match frame {
            Message::Frame { .. } => 0, Message::Change(..) => 1, Message::Still(..) => 2,
        });
        commands.classify(&["Open", "Start", "Resume", "Mode", "Retire", "Boundary"], |command| match command {
            Command::Open(..) => 0, Command::Start(..) => 1, Command::Resume(..) => 2, Command::Mode(..) => 3,
            Command::Retire(..) => 4, Command::Boundary { .. } => 5,
        });
    }
    (Input { frames, commands }, Inboxes { frames: media, commands: control })
}

pub(super) enum Command {
    Open(MonitorCapture, stills::Inputs, still_png::Inbox, QpcTick),
    Start(MonitorId, AdmissionBoundary),
    Retire(GeometryId, SessionTimeUs),
    Boundary { monitor: MonitorId, prefix: AdmissionBoundary, cutoff: AdmissionBoundary,
        available: bool, stop: Option<DrainLimits> },
    Resume(MonitorId, AdmissionBoundary),
    Mode(MonitorCapture, QpcTick),
}

#[derive(Clone, Copy)]
pub(super) struct FrameTime {
    pub id: FrameId,
    geometry: GeometryId,
    admission: AdmissionEpoch,
    source: SessionTimeUs,
    received: SessionTimeUs,
}

impl From<&FrameMetadata> for FrameTime {
    fn from(frame: &FrameMetadata) -> Self {
        Self { id: frame.id, geometry: frame.geometry.id, admission: frame.admission,
            source: frame.source_t_us, received: frame.recv_t_us }
    }
}

pub(super) enum Message {
    Frame { metadata: Arc<FrameMetadata>, score: Option<Option<f64>> },
    Still(FrameTime, Result<readback::Pixels, readback::Rejected>, Instant),
    Change(FrameTime, Option<f64>),
}

impl Message {
    fn stamp(&self) -> FrameTime {
        match self {
            Self::Frame { metadata, .. } => FrameTime::from(metadata.as_ref()),
            Self::Still(stamp, ..) | Self::Change(stamp, ..) => *stamp,
        }
    }
}

impl Command {
    fn precedes(&self, frame: FrameTime, clock: Option<ClockOrigin>) -> Result<bool, ProbeError> {
        // A late thumbnail or pixel result belongs to the original capture.
        // Ties use the opening period or geometry and the exclusive closing edge.
        let received = frame.received;
        Ok(match self {
            Self::Open(_, _, _, at) | Self::Mode(_, at) => {
                if let Self::Mode(mode, _) = self && mode.geometry.id.monitor == frame.id.monitor {
                    mode.geometry.id.epoch.0 <= frame.geometry.epoch.0
                } else {
                    clock.map(|origin| origin.time(*at)).transpose()?.is_none_or(|at| at <= received)
                }
            }
            Self::Start(id, boundary) | Self::Resume(id, boundary) => {
                if *id == frame.id.monitor { boundary.epoch.0 <= frame.admission.0 }
                else { boundary.time <= received }
            }
            Self::Retire(geometry, at) => {
                if geometry.monitor == frame.id.monitor { geometry.epoch.0 < frame.geometry.epoch.0 }
                else { *at <= received }
            },
            Self::Boundary { monitor, prefix, cutoff, .. } => {
                if *monitor != frame.id.monitor { cutoff.time <= received }
                else if prefix.epoch != frame.admission { prefix.epoch.0 < frame.admission.0 }
                else { frame.source >= prefix.time || received >= prefix.time }
            }
        })
    }
}

impl Inboxes {
    pub fn drained(&self) -> bool { self.commands.is_drained() && self.frames.is_drained() }
    pub fn empty(&self) -> bool { self.commands.is_empty() && self.frames.is_empty() }

    pub fn deliver(&mut self, history: &mut History, policy: &MediaSnapshot, worker: &WorkerSession, owner: &FramePolicy)
        -> Result<(), ProbeError> {
        let clock = worker.attempt_origin();
        // Each command sees the already posted frame prefix. New frame traffic
        // alone cannot prolong a CPU pass. Never keep a head across passes.
        let mut command = self.commands.try_recv().ok();
        let mut remaining = self.frames.depth();
        loop {
            if remaining == 0 {
                let Some(next) = command.take() else { break };
                history.command(next, policy, worker);
                command = self.commands.try_recv().ok();
                if command.is_some() { remaining = self.frames.depth(); }
                continue;
            }
            let Ok(frame) = self.frames.try_recv() else { remaining = 0; continue };
            remaining -= 1;
            // A control and its first frame can arrive between the two reads.
            loop {
                let next = match command.take() {
                    Some(next) => next,
                    None => {
                        let Ok(next) = self.commands.try_recv() else { break };
                        remaining = self.frames.depth();
                        next
                    }
                };
                if !next.precedes(frame.stamp(), clock)? {
                    command = Some(next);
                    break;
                }
                history.command(next, policy, worker);
            }
            history.receive(frame, policy, owner);
        }
        Ok(())
    }
}

pub(super) fn final_frame(frame: &FrameMetadata, scope: Interval, cutoff: SessionTimeUs) -> bool {
    frame.geometry.id == scope.geometry && frame.id.epoch == scope.capture
        && frame.admission == scope.admission && frame.source_t_us < cutoff && frame.recv_t_us < cutoff
}

struct StillDrain {
    prefix: AdmissionBoundary,
    cutoff: AdmissionBoundary,
    input_pending: bool,
    available: bool,
    stop: Option<DrainLimits>,
    reported: Option<StillDrainUpdate>,
}

struct Monitor {
    mode: MonitorCapture,
    start: Option<AdmissionBoundary>,
    drain: Option<StillDrain>,
    readback_since: Option<Instant>,
    png_since: Option<Instant>,
    history: FrameHistory,
    stills: Stills,
    png: still_png::Inbox,
}

impl Monitor {
    fn change(&mut self, id: FrameId, score: Option<f64>, policy: &MediaSnapshot) {
        let Some(frame) = self.history.records.iter_mut().rev().find(|f| f.metadata.id == id) else { return };
        self.history.change_revision += 1;
        frame.sampled_revision = Some(self.history.change_revision);
        frame.change = score;
        if score.is_some_and(|score| score > 0.0) && !policy.bans.rejects(&frame.metadata)
            && frame.metadata.geometry.id == self.mode.geometry.id
            && self.start.is_some_and(|start| start.epoch == frame.metadata.admission) {
            self.stills.changed(&frame.metadata);
        }
    }

    fn frame(&mut self, metadata: Arc<FrameMetadata>) {
        let history = &mut self.history;
        if history.records.len() == super::native::RECORDS && let Some(old) = history.records.pop_front() {
            self.stills.retire(old.metadata.id);
            history.last_evicted = Some(Arc::unwrap_or_clone(old.metadata));
            #[cfg(feature = "dev-log")]
            { history.metadata_compactions += 1; }
        }
        self.stills.remember(metadata.clone());
        history.records.push_back(NativeFrame::record(metadata));
    }
}

#[derive(Default)]
pub(super) struct History {
    // Capture closure and Input completion are independent.
    pub(super) input_finished: bool,
    monitors: HashMap<MonitorId, Monitor>,
}

impl History {
    #[cfg(test)]
    pub(super) fn fixture_resolved(&self, id: MonitorId) -> bool {
        self.monitors.get(&id).is_none_or(|m| m.drain.is_none() && m.stills.drained() && m.stills.pending_stages() == (false, false))
    }

    #[cfg(test)]
    pub(super) fn fixture(&mut self, id: MonitorId) -> (&mut Stills, &FrameHistory, &still_png::Inbox) {
        let monitor = self.monitors.get_mut(&id).unwrap();
        (&mut monitor.stills, &monitor.history, &monitor.png)
    }

    fn command(&mut self, msg: Command, policy: &MediaSnapshot, worker: &WorkerSession) {
        match msg {
            Command::Open(mode, inputs, png, _) => {
                self.monitors.insert(mode.geometry.id.monitor, Monitor { mode, start: None, drain: None, readback_since: None, png_since: None,
                    history: FrameHistory::default(), stills: Stills::open(inputs), png });
            },
            Command::Start(id, start) => if let Some(m) = self.monitors.get_mut(&id) {
                m.start = Some(start);
                m.stills.arm_start(start, m.mode.geometry.id);
            },
            Command::Resume(id, boundary) => if let Some(m) = self.monitors.get_mut(&id) {
                // Controller publishes Resume only after the prior input and
                // journal prefixes. Consume a co-delivered cutoff before reset.
                if let Some(end) = m.drain.take() {
                    if end.input_pending {
                        let certified = m.stills.prefix_processed(end.prefix);
                        m.stills.finish_input_prefix(end.prefix, &m.history, &m.mode, policy, worker.config(), certified, false);
                        m.stills.finish_boundary(end.prefix, end.cutoff, &m.history, &m.mode, false, false);
                        m.stills.work(&m.history, &policy.bans, &m.png, end.cutoff.time);
                    }
                    if let Some(report) = end.reported {
                        worker.report_still_drain(StillDrainUpdate { at: Instant::now(), finished: true, ..report });
                    }
                }
                m.start = Some(boundary);
                m.stills.clear_history();
                m.history = FrameHistory::default();
                m.stills.arm_start(boundary, m.mode.geometry.id);
            },
            Command::Retire(geometry, _) => if let Some(m) = self.monitors.get_mut(&geometry.monitor) {
                m.stills.prepare_epoch_end();
                m.stills.clear_history();
                m.history = FrameHistory::default();
            },
            Command::Boundary { monitor, prefix, cutoff, available, stop } =>
                if let Some(m) = self.monitors.get_mut(&monitor) {
                    // Stop can replace Pause in the same receive batch as the
                    // last PNG result. Finish the period actually reported.
                    let reported = m.drain.as_ref().and_then(|prior| prior.reported);
                    m.drain = Some(StillDrain { prefix, cutoff, available, stop, reported, input_pending: true });
                },
            Command::Mode(mode, _) => if let Some(m) = self.monitors.get_mut(&mode.geometry.id.monitor) {
                m.stills.geometry_changed(mode.geometry.id);
                if m.mode.capture_epoch != mode.capture_epoch {
                    m.stills.expire_native_epoch();
                    m.stills.clear_history();
                    m.history = FrameHistory::default();
                }
                m.mode = mode;
            },
        }
    }

    fn receive(&mut self, msg: Message, policy: &MediaSnapshot, owner: &FramePolicy) {
        match msg {
            Message::Frame { metadata, score } => if let Some(m) = self.monitors.get_mut(&metadata.id.monitor) {
                let id = metadata.id;
                let (epoch, at) = (metadata.admission, metadata.source_t_us);
                m.frame(metadata);
                // Between captures selection can redistribute, never create,
                // earlier sources. Keep them through any late approval change.
                owner.still_progress(id.monitor, epoch, at, |held| {
                    m.stills.retained_sources(held);
                    // A closed gap between two records also limits foreground fallback.
                    if let Some(first) = m.history.records.iter().find(|r| r.metadata.admission == epoch)
                        && let Some(span) = crate::package::revocation::timeline::Bounds::new(
                            m.stills.settled_history_start(epoch, first.metadata.retained_source().1.earliest), at) {
                        held.push((epoch, span));
                    }
                });
                if let Some(value) = score { m.change(id, value, policy); }
            },
            Message::Change(FrameTime { id, .. }, score) => if let Some(m) = self.monitors.get_mut(&id.monitor) {
                m.change(id, score, policy);
            },
            Message::Still(FrameTime { id, .. }, result, at) => if let Some(m) = self.monitors.get_mut(&id.monitor) {
                if result.is_ok() && m.stills.transfer_pending(id) { m.readback_since = Some(at); }
                m.stills.receive_copy(id, result);
            }
        }
    }

    pub fn step(&mut self, worker: &WorkerSession, owner: &FramePolicy, policy: &MediaSnapshot,
        closed: bool, now: Instant, written: Option<Instant>, pause: DrainLimits) -> Result<Option<Instant>, ProbeError> {
        let mut next = None;
        let mut offer = |at| next = Some(next.map_or(at, |old: Instant| old.min(at)));
        let clock = owner.origin();
        for (&id, monitor) in &mut self.monitors {
            let Monitor { mode, start, history, stills, png, drain, readback_since, png_since } = monitor;
            if closed { stills.close_input(); }
            let at = match clock {
                Some(origin) => Some(origin.time(super::clock::qpc()?)?),
                None => None,
            };
            let mut forced = None;
            let mut row_prefix = None;
            if let Some(end) = drain {
                // Stop outlives Input. Its terminal limits come with the capture
                // cutoff. Pause uses the events already consumed on this CPU.
                let stopping = end.stop.is_some();
                let limits = worker.capture_drain_limits(end.stop.unwrap_or(pause));
                // Finalization advances with still progress. Only forced closure cuts it short.
                forced = limits.forced;
                let expired = forced.is_some_and(|bound| now >= bound);
                if end.input_pending {
                    let bound = if stopping { limits.stop } else { limits.segment };
                    let certified = stills.prefix_processed(end.prefix);
                    if certified || self.input_finished || expired || bound.is_some_and(|at| now >= at) {
                        stills.finish_input_prefix(end.prefix, history, mode, policy, worker.config(), certified, stopping);
                        stills.finish_boundary(end.prefix, end.cutoff, history, mode, stopping, end.available);
                        end.input_pending = false;
                        *start = None;
                    } else if let Some(at) = bound { offer(at); }
                }
                if expired { stills.expire_drain(stopping); }
                let before = stills.work(history, &policy.bans, png, end.prefix.time);
                if !end.input_pending && !stills.drained() { row_prefix = Some(before); }
            } else if let (Some(open), Some(at)) = (*start, at) {
                row_prefix = stills.step(history, mode, policy, worker.config(), open.epoch, at, png);
                if let Some(deadline) = stills.next_deadline(at, now) { offer(deadline); }
            }
            let (reading, encoding) = stills.pending_stages();
            *readback_since = reading.then_some(readback_since.unwrap_or(now));
            if encoding {
                let since = png_since.get_or_insert(now);
                if let Some(at) = written { *since = (*since).max(at); }
            } else { *png_since = None; }
            let deadline = readback_since.iter().chain(png_since.iter()).min().map(|since| *since + still_png::PROGRESS_WAIT);
            if let Some(until) = deadline {
                if now >= until {
                    return Err(super::unavailable("The still pipeline made no readback or PNG write progress for 15 seconds"));
                }
                offer(until);
            }
            if let Some(before) = row_prefix { stills.advance_rows(before, deadline); }
            if closed && drain.is_none() {
                stills.flush_diagnostics();
                #[cfg(feature = "dev-log")]
                crate::devlog::devlog!("still_buffer", "closed monitor={} counters={:?}", id.0, stills.counters);
            }
            if let Some(end) = drain {
                let stopping = end.stop.is_some();
                let done = !end.input_pending && stills.drained() && deadline.is_none();
                if let Some(until) = deadline && end.reported.is_none_or(|prior|
                    prior.at != until || prior.cutoff != end.cutoff || prior.stopping != stopping) {
                    let report = StillDrainUpdate { monitor: id, cutoff: end.cutoff, stopping, at: until, finished: false };
                    worker.report_still_drain(report);
                    end.reported = Some(report);
                }
                if done {
                    if let Some(report) = end.reported {
                        worker.report_still_drain(StillDrainUpdate { at: now, finished: true, ..report });
                    }
                    stills.advance_boundary(end.cutoff.time);
                    stills.flush_diagnostics();
                    #[cfg(feature = "dev-log")]
                    crate::devlog::devlog!("still_buffer", "final monitor={} counters={:?}", id.0, stills.counters);
                    if !stopping { *drain = None; }
                } else if let Some(bound) = forced.filter(|bound| *bound > now) { offer(bound); }
            }
        }
        self.monitors.retain(|_, m| {
            if let Some(end) = &m.drain {
                if end.stop.is_none() && closed { return false; }
                return end.input_pending || !m.stills.drained() || m.png_since.is_some() || m.readback_since.is_some();
            }
            !closed
        });
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use super::super::{readback::fixture_pixels, still_time::{self, Adjustment, Missing}};

    fn fixture() -> (Monitor, Interval, still_png::Worker) {
        let (png, mut rows, worker) = still_png::Worker::new(1);
        let (owner, interval) = monitor_fixture(png, rows.remove(0), MonitorId(1));
        (owner, interval, worker)
    }

    fn monitor_fixture(png: still_png::Inbox, rows: super::super::still_rows::Rows, monitor: MonitorId) -> (Monitor, Interval) {
        let (_, stills) = Stills::new(rows, Default::default());
        let mut meta = fixture_pixels(1).metadata;
        meta.geometry.id.monitor = monitor;
        let interval = Interval { geometry: meta.geometry.id, capture: meta.id.epoch,
            admission: meta.admission, elevated: false };
        let mode = MonitorCapture {
            device_path: "selection".into(), geometry: meta.geometry, capture_epoch: meta.id.epoch,
            refresh_numerator: None, refresh_denominator: None, rotation: 0, primary: true,
            hdr: false, sdr_white_level: None, conversion: meta.color, tone_map: None,
            fp16_fallback_hresult: None, border_visible: true, cursor_in_pixels: false, video_connected: true,
            counters: Default::default(), unavailable: Default::default(),
        };
        (Monitor { mode, start: None, drain: None, readback_since: None, png_since: None,
            history: FrameHistory::default(), stills, png }, interval)
    }

    #[test]
    fn r17_preaction_gap_survives_still_progress() {
        use super::super::context::identity::WindowProcess;
        use crate::protocol::{WindowId, QpcTick, ipc::ProcessInstance};
        use std::num::NonZeroU32;
        let (monitor, interval, _writer) = fixture();
        let id = interval.geometry.monitor;
        let mut history = History::default();
        history.monitors.insert(id, monitor);
        let pipeline = Arc::new(super::super::pipeline::Pipeline::new([id].into_iter()));
        let owner = FramePolicy::with_notifications(pipeline.notifier());
        let (_capture, video) = owner.connect_monitor(id).unwrap();
        let epoch = interval.admission;
        let boundary = crate::session::AdmissionBoundary { epoch, qpc: QpcTick(0), time: SessionTimeUs(0) };
        let window = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 } };
        video.media_progress(epoch, SessionTimeUs(150_000), vec![]);
        let deliver = |history: &mut History, n| history.receive(Message::Frame {
            metadata: fixture_pixels(n).metadata.into(), score: None }, &owner.still_snapshot(), &owner);
        deliver(&mut history, 1); // 50 ms
        owner.fixture_foreground_change(SessionTimeUs(60_000));
        owner.publish(Some(window), SessionTimeUs(70_000), boundary, false);
        deliver(&mut history, 2); // 100 ms, neither frame intersects the gap
        owner.fixture_foreground_change(SessionTimeUs(110_000));
        let span = owner.still_snapshot().bans.preaction_window(epoch, SessionTimeUs(120_000)).unwrap();
        assert_eq!((span.earliest.0, span.latest.0), (70_000, 109_999));
    }

    #[test]
    fn frame_times_survive_both_boundary_and_pixel_arrival_orders() {
        for early_boundary in [false, true] {
            let (monitor, interval, _writer) = fixture();
            let id = interval.geometry.monitor;
            let mut history = History::default();
            history.monitors.insert(id, monitor);
            let worker = WorkerSession::still_fixture(std::env::temp_dir());
            let owner = FramePolicy::default();
            let snapshot = owner.still_snapshot();
            let (output, mut incoming) = inputs(Default::default());
            let first = fixture_pixels(100);
            let last = fixture_pixels(101);
            let prefix = AdmissionBoundary { epoch: interval.admission, qpc: QpcTick(101), time: last.metadata.recv_t_us };
            let boundary = Command::Boundary { monitor: id, prefix, cutoff: prefix, available: true, stop: Some(DrainLimits::default()) };
            let mut deliver = |history: &mut History| incoming.deliver(history, &snapshot, &worker, &owner)
                .unwrap_or_else(|e| panic!("{e}"));
            for pixels in [&first, &last] {
                output.frames.send(Message::Frame { metadata: pixels.metadata.clone().into(), score: None });
            }
            if !early_boundary { deliver(&mut history); }
            output.commands.send(boundary);
            if early_boundary { deliver(&mut history); }
            for pixels in [first, last] {
                output.frames.send(Message::Still((&pixels.metadata).into(), Ok(pixels), Instant::now()));
            }
            drop(output);
            deliver(&mut history);
            assert!(incoming.drained());
            let monitor = &history.monitors[&id];
            assert_eq!(monitor.drain.as_ref().unwrap().prefix, prefix);
            let final_source = monitor.history.last_matching(|frame| final_frame(frame, interval, prefix.time)).unwrap();
            assert_eq!(final_source.metadata.id.sequence.0, 100);
            assert_eq!(monitor.history.records.back().unwrap().metadata.id.sequence.0, 101);
        }
    }

    #[test]
    fn equal_times_preserve_geometry_and_admission_across_pause_and_stop() {
        let first = fixture_pixels(100).metadata;
        let old = FrameTime::from(&first);
        let id = first.id.monitor;
        let pause = AdmissionBoundary { epoch: old.admission, qpc: QpcTick(7), time: old.received };
        let resume = AdmissionBoundary { epoch: AdmissionEpoch(old.admission.0 + 1), ..pause };
        let mut new = old;
        new.geometry.epoch.0 += 1;
        new.admission = resume.epoch;
        let retire = Command::Retire(old.geometry, old.received);
        let reopen = Command::Resume(id, resume);
        for command in [retire, reopen] {
            assert!(matches!(command.precedes(old, None), Ok(false)));
            assert!(matches!(command.precedes(new, None), Ok(true)));
        }
        let stop = AdmissionBoundary { time: SessionTimeUs(pause.time.0 + 1), ..pause };
        let boundary = Command::Boundary { monitor: id, prefix: pause, cutoff: stop, available: true,
            stop: Some(DrainLimits::default()) };
        assert!(matches!(boundary.precedes(old, None), Ok(true)));
        assert!(matches!(boundary.precedes(FrameTime { received: old.source, ..old }, None), Ok(false)));
    }

    #[test]
    fn a_retirement_does_not_hide_another_monitors_mode_at_the_same_instant() {
        let (monitor, interval, _writer) = fixture();
        let id = interval.geometry.monitor;
        let mut mode = monitor.mode.clone();
        mode.geometry.id.epoch.0 += 1;
        mode.capture_epoch.0 += 1;
        let mut metadata = fixture_pixels(101).metadata;
        metadata.id.epoch = mode.capture_epoch;
        metadata.geometry.id = mode.geometry.id;
        let other = GeometryId { monitor: MonitorId(2), ..interval.geometry };
        let mut history = History::default();
        history.monitors.insert(id, monitor);
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let owner = FramePolicy::default();
        let (output, mut incoming) = inputs(Default::default());
        output.commands.send(Command::Retire(other, metadata.recv_t_us));
        output.commands.send(Command::Mode(mode, QpcTick(101)));
        output.frames.send(Message::Frame { metadata: metadata.clone().into(), score: None });
        drop(output);
        incoming.deliver(&mut history, &owner.still_snapshot(), &worker, &owner)
            .unwrap_or_else(|e| panic!("{e}"));
        let monitor = &history.monitors[&id];
        assert_eq!(monitor.mode.capture_epoch, metadata.id.epoch);
        assert_eq!(monitor.history.records.back().unwrap().metadata.id, metadata.id);
        assert!(incoming.drained());
    }

    #[test]
    fn frame_pressure_does_not_displace_a_control_on_another_monitor() {
        let (output, mut incoming) = inputs(Default::default());
        let metadata = Arc::new(fixture_pixels(100).metadata);
        let other = GeometryId { monitor: MonitorId(2), ..metadata.geometry.id };
        output.commands.send(Command::Retire(other, metadata.recv_t_us));
        for _ in 0..=channel::CAPACITY {
            output.frames.send(Message::Frame { metadata: metadata.clone(), score: None });
        }
        assert_eq!(incoming.frames.depth(), channel::CAPACITY);
        assert!(matches!(incoming.commands.try_recv(), Ok(Command::Retire(id, _)) if id == other));
        drop(output);
        assert!(!incoming.drained());
        while incoming.frames.try_recv().is_ok() {}
        assert!(incoming.drained());
    }

    #[test]
    fn png_writes_and_background_copies_do_not_extend_another_selected_readback() {
        let (png, rows, mut writer) = still_png::Worker::new(2);
        let policy = FramePolicy::default();
        let snapshot = policy.still_snapshot();
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let mut history = History::default();
        let now = Instant::now();
        let until = now + still_png::PROGRESS_WAIT;
        let (encoding, reading) = (MonitorId(1), MonitorId(2));
        for (monitor, row) in [encoding, reading].into_iter().zip(rows) {
            let (mut owner, scope) = monitor_fixture(png.clone(), row, monitor);
            let mut pixels = fixture_pixels(1);
            pixels.metadata.geometry.id = scope.geometry;
            pixels.metadata.id.monitor = monitor;
            let meta = pixels.metadata.clone();
            owner.frame(meta.clone().into());
            assert!(owner.stills.fixture_try_select(&owner.history, &meta));
            if monitor == encoding { owner.stills.receive_copy(meta.id, Ok(pixels)); }
            owner.stills.work(&owner.history, &snapshot.bans, &owner.png, meta.recv_t_us);
            history.monitors.insert(monitor, owner);
        }
        writer.receive_jobs();
        assert_eq!(writer.fixture_jobs(), (1, 1));
        let step = |h: &mut History, at, written| h.step(&session, &policy, &snapshot, false, at, written, DrainLimits::default());
        assert_eq!(step(&mut history, now, None).unwrap_or_else(|e| panic!("{e}")), Some(until));
        let at = until - Duration::from_secs(1);
        let owner = history.monitors.get_mut(&reading).unwrap();
        let mut background = fixture_pixels(2);
        background.metadata.geometry.id = owner.mode.geometry.id;
        background.metadata.id.monitor = reading;
        owner.frame(background.metadata.clone().into());
        history.receive(Message::Still((&background.metadata).into(), Ok(background), at), &snapshot, &policy);
        assert_eq!(step(&mut history, at, Some(at)).unwrap_or_else(|e| panic!("{e}")), Some(until));
        assert_eq!(history.monitors[&encoding].png_since, Some(at));
        assert_eq!(history.monitors[&reading].readback_since, Some(now));
        assert!(step(&mut history, until, Some(until)).is_err());
    }

    #[test]
    fn a_pause_uses_live_suspend_limits_without_restarting_input_time() {
        let (owner, scope, _worker) = fixture();
        let monitor = scope.geometry.monitor;
        let prefix = AdmissionBoundary { epoch: scope.admission, qpc: crate::protocol::QpcTick(10), time: SessionTimeUs(10) };
        let policy = FramePolicy::default();
        let snapshot = policy.still_snapshot();
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let mut history = History::default();
        history.monitors.insert(monitor, owner);
        history.command(Command::Boundary { monitor, prefix, cutoff: prefix, available: false, stop: None },
            &snapshot, &session);
        let at = Instant::now() + Duration::from_secs(4);
        let mut step = |now, forced| history.step(&session, &policy, &snapshot, false, now, None,
            DrainLimits { forced, ..Default::default() }).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(step(at - Duration::from_secs(1), Some(at)), Some(at));
        assert_eq!(step(at, None), None);
        assert_eq!(step(at, Some(at)), None);
        assert!(history.monitors[&monitor].drain.is_none());
    }

    #[test]
    fn r17_stills_fifo_late_progress_or_input_exit() {
        for failed in [false, true] {
            let (mut owner, scope, _worker) = fixture();
            let (_, mut rows, _rows_worker) = still_png::Worker::new(1);
            let (requests, stills) = Stills::new(rows.remove(0), Default::default());
            owner.stills = stills;
            let monitor = scope.geometry.monitor;
            let prefix = AdmissionBoundary { epoch: scope.admission, qpc: crate::protocol::QpcTick(10), time: SessionTimeUs(10) };
            let policy = FramePolicy::default();
            let snapshot = policy.still_snapshot();
            let session = WorkerSession::still_fixture(std::env::temp_dir());
            let mut history = History::default();
            history.monitors.insert(monitor, owner);
            let start = Instant::now();
            let deadline = start + Duration::from_secs(10);
            history.command(Command::Boundary { monitor, prefix, cutoff: prefix, available: false,
                stop: Some(DrainLimits { stop: Some(deadline), ..Default::default() }) }, &snapshot, &session);
            requests.input_progress(prefix.time, true);
            let step = |h: &mut History, us| h.step(&session, &policy, &snapshot, true,
                start + Duration::from_micros(us), None, DrainLimits::default()).unwrap_or_else(|e| panic!("{e}"));
            for us in [2_999_999, 3_000_000, 3_000_001, 4_000_000] {
                assert_eq!(step(&mut history, us), Some(deadline));
                assert!(history.monitors[&monitor].drain.as_ref().unwrap().input_pending);
            }
            if failed { history.input_finished = true; }
            else { requests.input_progress(SessionTimeUs(11), true); }
            assert_eq!(step(&mut history, 4_000_001), None);
            assert!(!history.monitors.contains_key(&monitor));
        }
    }

    #[test]
    fn r17_stills_fifo_pause_and_resume_in_one_pass() {
        let (mut owner, scope, _worker) = fixture();
        let (_, mut rows, _rows_worker) = still_png::Worker::new(1);
        let (requests, stills) = Stills::new(rows.remove(0), Default::default());
        owner.stills = stills;
        let monitor = scope.geometry.monitor;
        let prefix = AdmissionBoundary { epoch: scope.admission, qpc: QpcTick(10), time: SessionTimeUs(10) };
        let resume = AdmissionBoundary { epoch: AdmissionEpoch(scope.admission.0 + 1), qpc: QpcTick(20), time: SessionTimeUs(20) };
        let policy = FramePolicy::default();
        let snapshot = policy.still_snapshot();
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let mut history = History::default();
        history.monitors.insert(monitor, owner);
        requests.input_progress(SessionTimeUs(11), true);
        history.command(Command::Boundary { monitor, prefix, cutoff: prefix, available: false, stop: None }, &snapshot, &session);
        history.command(Command::Resume(monitor, resume), &snapshot, &session);
        let m = history.monitors.get_mut(&monitor).unwrap();
        assert!(m.drain.is_none());
        assert_eq!(m.start, Some(resume));
        assert!(m.stills.prefix_processed(prefix));
        assert!(!m.stills.prefix_processed(resume));
    }

    #[test]
    fn stop_keeps_the_reported_pause_until_the_last_result_is_handled() {
        let (mut owner, scope, _worker) = fixture();
        let monitor = scope.geometry.monitor;
        let prefix = AdmissionBoundary { epoch: scope.admission, qpc: crate::protocol::QpcTick(10), time: SessionTimeUs(10) };
        let cutoff = AdmissionBoundary { qpc: crate::protocol::QpcTick(11), time: SessionTimeUs(11), ..prefix };
        let at = Instant::now() + still_png::PROGRESS_WAIT;
        let pause = StillDrainUpdate { monitor, cutoff: prefix, stopping: false, at, finished: false };
        owner.drain = Some(StillDrain { prefix, cutoff: prefix, available: true,
            input_pending: false, stop: None, reported: Some(pause) });
        let mut history = History::default();
        history.monitors.insert(monitor, owner);
        let policy = FramePolicy::default();
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let deadline = Instant::now() + Duration::from_secs(10);
        history.command(Command::Boundary { monitor, prefix, cutoff, available: true,
            stop: Some(DrainLimits { stop: Some(deadline), ..Default::default() }) }, &policy.still_snapshot(), &session);
        let end = history.monitors[&monitor].drain.as_ref().unwrap();
        assert!(end.stop.is_some());
        assert_eq!(end.cutoff, cutoff);
        let reported = end.reported.unwrap();
        assert_eq!(reported.cutoff, prefix);
        assert_eq!(reported.at, at);
        assert!(!reported.stopping);
        assert!(end.input_pending);
        let now = deadline - Duration::from_secs(1);
        let previous = DrainLimits { forced: Some(now), ..Default::default() };
        assert_eq!(history.step(&session, &policy, &policy.still_snapshot(), true, now, None, previous)
            .unwrap_or_else(|e| panic!("{e}")), Some(deadline));
        assert_eq!(history.step(&session, &policy, &policy.still_snapshot(), true, deadline, None, previous)
            .unwrap_or_else(|e| panic!("{e}")), None);
        assert!(!history.monitors.contains_key(&monitor));
    }

    #[test]
    fn final_selection_excludes_a_frame_received_at_closure() {
        let (mut owner, interval, _worker) = fixture();
        let [first, second, last] = [1, 2, 3].map(|n| fixture_pixels(n).metadata);
        owner.frame(first.clone().into());
        owner.frame(second.clone().into());
        owner.frame(last.clone().into());
        for (cutoff, expected) in [(last.source_t_us, second.id), (last.recv_t_us, second.id),
            (SessionTimeUs(last.recv_t_us.0 + 1), last.id)] {
            let frame = owner.history.last_matching(|meta| final_frame(meta, interval, cutoff)).unwrap();
            assert_eq!(frame.metadata.id, expected);
        }
    }

    #[test]
    fn next_requires_the_first_strict_successor_in_a_proven_history() {
        let (mut owner, interval, _worker) = fixture();
        let [first, second, third] = [1, 2, 3].map(|n| fixture_pixels(n).metadata);
        owner.frame(first.clone().into());
        owner.frame(second.clone().into());
        owner.frame(third.clone().into());
        let next = |h: &FrameHistory, end| still_time::next(h, interval, end).map(|opt| opt.map(|f| f.metadata.id));
        assert_eq!(next(&owner.history, first.source_t_us).unwrap(), Some(second.id));
        assert_eq!(next(&owner.history, third.source_t_us).unwrap(), None);
        let mut retired = fixture_pixels(0).metadata;
        retired.source_t_us = SessionTimeUs(11);
        owner.history.last_evicted = Some(retired);
        assert!(matches!(next(&owner.history, SessionTimeUs(10)), Err(Missing::HistoryLost)));
        assert_eq!(next(&owner.history, SessionTimeUs(11)).unwrap(), Some(first.id));
    }

    #[test]
    fn only_compacting_cpu_history_marks_the_missing_prefix() {
        let (mut owner, interval, _worker) = fixture();
        let [first, last] = [1, 3].map(|n| fixture_pixels(n).metadata);
        owner.frame(first.clone().into());
        owner.frame(last.clone().into());
        assert!(owner.history.last_evicted.is_none());
        assert_eq!(owner.history.records.front().unwrap().metadata.id, first.id);
        for n in 4..=super::super::native::RECORDS as u64 + 2 {
            owner.frame(fixture_pixels(n).metadata.into());
        }
        assert_eq!(owner.history.last_evicted.as_ref().unwrap().id, first.id);
        assert!(matches!(still_time::next(&owner.history, interval, SessionTimeUs(0)), Err(Missing::HistoryLost)));
        let query = |at| still_time::preceding(&owner.history, interval,
            Adjustment::from_receipt(SessionTimeUs(at), None).unwrap(), (100, 1));
        let pair = query(150_001);
        assert_eq!(pair.before.unwrap().metadata.id, last.id);
        assert!(matches!(pair.seen, Err(Missing::HistoryLost)));
        assert!(matches!(query(150_000).before, Err(Missing::HistoryLost)));
    }
}
