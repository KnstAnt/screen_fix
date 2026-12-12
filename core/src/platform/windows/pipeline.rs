//! E2: bounded readiness routing. Domain owners and their queues remain authoritative.
use std::{sync::{Arc, OnceLock, Weak}, time::Instant};
#[cfg(test)]
use std::sync::{Mutex, PoisonError};
#[cfg(test)]
use std::{io, sync::atomic::{AtomicBool, AtomicU64, Ordering}, thread::{self, JoinHandle, Thread}};
use crate::protocol::MonitorId;

pub(super) mod channel;

#[derive(Clone, Copy)]
pub(super) enum Event { Control = 1, Policy = 2, Input = 4, Topology = 8, Video = 16, Wgc = 64, Gpu = 128, Png = 256 }
#[cfg(test)]
const DEADLINE: u32 = 32;
#[cfg(test)]
const REASON_BITS: u32 = 9;
#[cfg(test)]
const REASON_MASK: u64 = (1 << REASON_BITS) - 1;

#[derive(Clone, Default)]
pub(super) struct Notify(Option<Arc<Pipeline>>);
#[derive(Clone, Copy)]
pub(super) struct InputOpening {
    pub elevated: bool,
    pub boundary: crate::session::AdmissionBoundary,
    pub tick_anchor: Option<crate::protocol::MessageTickAnchor>,
}

impl From<super::controller::Receipt> for InputOpening {
    fn from(receipt: super::controller::Receipt) -> Self {
        Self { boundary: receipt.boundary, tick_anchor: receipt.tick_anchor, elevated: false }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct DrainLimits {
    pub stop: Option<Instant>,
    pub segment: Option<Instant>,
    pub forced: Option<Instant>,
    pub finalization: Option<Instant>,
}

/// Retain independent facts when input completion races with a lifecycle transition.
#[derive(Clone, Default)]
pub(super) struct Boundaries {
    pub source_change: Option<super::controller::SourceChange>,
    pub preparation: Option<Arc<super::controller::SourcePreparation>>,
    pub cancelled_preparation: Option<crate::protocol::AdmissionEpoch>,
    // A present snapshot can also clear a completed suspend restriction.
    pub drain_limits: Option<DrainLimits>,
    pub input_opening: Option<InputOpening>,
    pub processed: Option<crate::session::AdmissionBoundary>,
    pub cutoff: Option<(crate::session::AdmissionBoundary, InputOpening)>,
    pub reopened: Option<(crate::session::AdmissionBoundary, crate::session::AdmissionBoundary)>,
    pub stopped: Option<bool>,
    pub stop_receipt: Option<crate::session::AdmissionBoundary>,
    pub pause_reasons: Option<(crate::session::AdmissionBoundary, Arc<[crate::session::PauseReason]>)>,
    pub resumed_reasons: Option<(crate::session::AdmissionBoundary, Arc<[crate::session::PauseReason]>)>,
}

impl Boundaries {
    // Each consumer already folds unread boundary facts before acting on them.
    // Preserve the same facts when the single pending slot is occupied.
    fn publish(self, sender: &channel::Sender<Self>) {
        sender.send_merged(self, |new, mut old| {
            old.merge(std::mem::take(new));
            *new = old;
        });
    }

    fn merge(&mut self, other: Self) {
        let newer = |a: Option<crate::session::AdmissionBoundary>, b: Option<crate::session::AdmissionBoundary>| {
            a.into_iter().chain(b).max_by_key(|cut| (cut.epoch.0, cut.qpc))
        };
        self.source_change = self.source_change.take().into_iter().chain(other.source_change)
            .max_by_key(|endpoint| endpoint.epoch.0);
        self.cancelled_preparation = self.cancelled_preparation.into_iter()
            .chain(other.cancelled_preparation).max_by_key(|epoch| epoch.0);
        self.preparation = self.preparation.take().into_iter().chain(other.preparation)
            .max_by_key(|pending| pending.epoch.0)
            .filter(|pending| self.cancelled_preparation.is_none_or(|epoch| epoch.0 < pending.epoch.0));
        self.input_opening = self.input_opening.into_iter().chain(other.input_opening)
            .max_by_key(|r| (r.boundary.epoch.0, r.tick_anchor.map(|a| a.qpc)));
        if other.drain_limits.is_some() { self.drain_limits = other.drain_limits; }
        self.processed = newer(self.processed, other.processed);
        if other.pause_reasons.is_some() { self.pause_reasons = other.pause_reasons; }
        if other.resumed_reasons.is_some() { self.resumed_reasons = other.resumed_reasons; }
        // Stop during a pause repeats its cutoff. Keep the tick anchor sampled at that closure.
        if let Some((cut, _)) = other.cutoff
            && self.cutoff.is_none_or(|(prior, _)| (prior.epoch.0, prior.qpc) < (cut.epoch.0, cut.qpc)) {
            self.cutoff = other.cutoff;
        }
        self.reopened = self.reopened.into_iter().chain(other.reopened).max_by_key(|(_, start)| start.epoch.0);
        self.stopped = self.stopped.max(other.stopped);
        self.stop_receipt = newer(self.stop_receipt, other.stop_receipt);
    }
}

pub(super) struct InputPrefix {
    receive: channel::Receiver<Boundaries>,
    latest: Boundaries,
}

impl InputPrefix {
    pub fn new(receive: channel::Receiver<Boundaries>) -> Self {
        Self { receive, latest: Boundaries::default() }
    }

    pub fn starting(&mut self) -> bool {
        self.refresh();
        self.latest.stopped.is_none() && self.latest.input_opening.is_none() && self.latest.cutoff.is_none()
    }

    pub fn stopped(&mut self) -> Result<bool, super::ProbeError> {
        self.refresh();
        if self.latest.stopped == Some(true) { return Err(super::unavailable("The session clock or lifecycle controller failed")); }
        Ok(self.latest.stopped.is_some())
    }

    pub fn wait_for_start(&mut self, origin: impl Fn() -> Option<crate::protocol::ClockOrigin>)
        -> Result<Option<super::controller::RecordingStart>, super::ProbeError> {
        loop {
            let stopped = self.stopped()?;
            if let Some(open) = self.latest.input_opening {
                let clock = origin().ok_or_else(|| super::unavailable("Missing attempt clock at Start"))?;
                return Ok(Some(super::controller::RecordingStart { clock, boundary: open.boundary, elevated: open.elevated }));
            }
            if stopped { return Ok(None); }
            self.receive.wait(None);
        }
    }

    /// One read covers both sides of the preparation → opening transition.
    pub fn authorizes_collector(&mut self, epoch: crate::protocol::AdmissionEpoch) -> bool {
        self.refresh();
        if self.latest.stopped.is_some() { return false; }
        if let Some(pending) = &self.latest.preparation {
            return pending.epoch == epoch;
        }
        self.open_source(epoch, true)
    }

    fn open_source(&self, epoch: crate::protocol::AdmissionEpoch, elevated: bool) -> bool {
        self.latest.stopped.is_none() && self.latest.preparation.is_none()
            && self.latest.input_opening.is_some_and(|open| open.elevated == elevated && open.boundary.epoch == epoch)
            && self.latest.cutoff.is_none_or(|(cut, _)| cut.epoch.0 < epoch.0)
    }

    pub fn source_active(&mut self, epoch: crate::protocol::AdmissionEpoch, elevated: bool) -> bool {
        self.refresh();
        self.open_source(epoch, elevated)
    }

    pub fn capture_source(&mut self, epoch: crate::protocol::AdmissionEpoch)
        -> Option<crate::package::metadata::SelectedSourceKind> {
        use crate::package::metadata::SelectedSourceKind;
        self.refresh();
        let elevated = self.latest.input_opening?.elevated;
        if !self.open_source(epoch, elevated) || !self.latest.source_change.as_ref()?.live(epoch) {
            return None;
        }
        Some(if elevated { SelectedSourceKind::Elevated } else { SelectedSourceKind::Ordinary })
    }

    pub fn take_source_change(&mut self) -> Option<super::controller::SourceChange> {
        self.latest.source_change.take()
    }

    pub fn source_preparation(&mut self) -> Option<Arc<super::controller::SourcePreparation>> {
        self.refresh();
        if self.latest.stopped.is_some() { return None; }
        self.latest.preparation.clone()
    }

    pub fn refresh(&mut self) {
        loop {
            match self.receive.try_recv() {
                Ok(value) => self.latest.merge(value),
                Err(concurrent_queue::PopError::Empty) => return,
                Err(concurrent_queue::PopError::Closed) => {
                    // The FIFO is drained. Without a terminal boundary the lifecycle producer failed.
                    self.latest.stopped.get_or_insert(true);
                    return;
                }
            }
        }
    }

    pub fn admission(&mut self, at: crate::protocol::QpcTick, origin: impl FnOnce() -> Option<crate::protocol::ClockOrigin>) -> Result<super::controller::Admission, super::ProbeError> {
        use super::controller::Admission;
        self.refresh();
        if self.latest.stopped == Some(true) { return Err(super::unavailable("The session clock or lifecycle controller failed")); }
        let cutoff = self.latest.cutoff.map(|(cut, _)| cut);
        if self.latest.stopped.is_some() || cutoff.is_some_and(|cut| self.latest.input_opening.is_none_or(|r| r.boundary.epoch <= cut.epoch)) {
            return Ok(Admission::Closed(cutoff));
        }
        Ok(match self.latest.input_opening {
            Some(open) => Admission::Open(super::controller::Receipt { qpc: at, boundary: open.boundary, tick_anchor: open.tick_anchor,
                clock: origin().ok_or_else(|| super::unavailable("Missing attempt clock for open input"))? }),
            None => Admission::Starting,
        })
    }

    pub fn after_source_service(&mut self, previous: super::controller::Receipt, now: crate::protocol::QpcTick)
        -> Result<std::ops::ControlFlow<Option<crate::session::AdmissionBoundary>, super::controller::Receipt>, super::ProbeError> {
        use super::controller::Admission;
        use std::ops::ControlFlow;
        match self.admission(now, || Some(previous.clock))? {
            Admission::Open(current) if current.boundary == previous.boundary => Ok(ControlFlow::Continue(current)),
            Admission::Closed(cutoff) => Ok(ControlFlow::Break(cutoff)),
            _ => Err(super::unavailable("Input admission changed while servicing the source")),
        }
    }

    /// Kind selected with the opening used by the current admission or closing receipt.
    pub fn source_opening(&self, opening: crate::session::AdmissionBoundary) -> Result<InputOpening, super::ProbeError> {
        self.latest.input_opening.into_iter().chain(self.latest.cutoff.map(|(_, open)| open))
            .find(|open| open.boundary == opening)
            .ok_or_else(|| super::unavailable("Missing source for the input admission"))
    }

    pub fn epoch_cutoff(&mut self, opening: crate::session::AdmissionBoundary, missing: &'static str)
        -> Result<Option<crate::session::AdmissionBoundary>, super::ProbeError> {
        self.refresh();
        if self.latest.stopped == Some(true) { return Err(super::unavailable("The session clock or lifecycle controller failed")); }
        if let Some(cutoff) = self.latest.cutoff.map(|(cut, _)| cut).into_iter()
            .chain(self.latest.reopened.map(|(cut, _)| cut))
            .find(|cut| cut.epoch == opening.epoch) {
            return Ok(Some(cutoff));
        }
        if self.latest.stopped.is_some() || self.latest.reopened.is_some_and(|(_, next)| next.epoch > opening.epoch) {
            return Err(super::unavailable(missing));
        }
        Ok(None)
    }

    pub fn closing_receipt(&mut self, cutoff: crate::session::AdmissionBoundary, origin: Option<crate::protocol::ClockOrigin>) -> Result<super::controller::Receipt, super::ProbeError> {
        self.refresh();
        if self.latest.stopped == Some(true) { return Err(super::unavailable("The session clock or lifecycle controller failed")); }
        let (_, open) = self.latest.cutoff.filter(|(cut, open)| *cut == cutoff && open.boundary.epoch == cut.epoch
            && open.boundary.qpc <= cut.qpc).ok_or_else(|| super::unavailable("The foreground prefix does not match the closed epoch"))?;
        Ok(super::controller::Receipt { qpc: cutoff.qpc, boundary: open.boundary, tick_anchor: open.tick_anchor,
            clock: origin.ok_or_else(|| super::unavailable("Missing attempt clock for closed input"))? })
    }

    pub fn withdrawal_cutoff(&mut self, epoch: crate::protocol::AdmissionEpoch, observed: crate::protocol::QpcTick) -> crate::protocol::QpcTick {
        self.refresh();
        // Resume retains the previous cutoff even if a newer epoch has already closed.
        self.latest.cutoff.map(|(cut, _)| cut).into_iter()
            .chain(self.latest.reopened.map(|(cut, _)| cut))
            .filter(|cut| cut.epoch == epoch)
            .fold(observed, |earliest, cut| earliest.min(cut.qpc))
    }

    pub fn input_processed(&mut self, boundary: crate::session::AdmissionBoundary) -> Result<bool, super::ProbeError> {
        self.refresh();
        if self.latest.processed == Some(boundary) { return Ok(true); }
        if self.receive.is_closed() && self.receive.is_empty() {
            return Err(super::unavailable("The admission input closed before Input finished its prefix"));
        }
        if self.latest.stopped == Some(true) { return Err(super::unavailable("The session clock or lifecycle controller failed")); }
        Ok(false)
    }

    pub fn latest_limits(&mut self) -> DrainLimits {
        self.refresh();
        self.latest.drain_limits.unwrap_or_default()
    }

    pub fn drain_state(&mut self, cutoff: crate::session::AdmissionBoundary)
        -> Result<(bool, DrainLimits), super::ProbeError>
    {
        let processed = self.input_processed(cutoff)?;
        Ok((processed, self.latest.drain_limits.unwrap_or_default()))
    }

    pub fn stop_receipt(&mut self) -> Option<crate::session::AdmissionBoundary> {
        self.refresh();
        self.latest.stop_receipt
    }

    pub fn pause_interval_reasons(&mut self, closed: crate::session::AdmissionBoundary) -> Vec<crate::session::PauseReason> {
        self.refresh();
        self.latest.resumed_reasons.iter().chain(self.latest.pause_reasons.iter())
            .find(|(cut, _)| *cut == closed).map_or_else(Vec::new, |(_, reasons)| reasons.to_vec())
    }

    /// Classify at detection even when Resume or Stop arrived before delivery.
    pub fn health_pause(&mut self, detected: crate::protocol::SessionTimeUs) -> Option<crate::protocol::SessionTimeUs> {
        self.refresh();
        if let Some((cut, opened)) = self.latest.reopened
            && cut.time <= detected && detected < opened.time {
            return Some(cut.time);
        }
        let (cut, _) = self.latest.pause_reasons.as_ref()?;
        if detected < cut.time || self.latest.reopened.is_some_and(|(previous, _)| previous == *cut)
            || self.latest.stopped.is_some() && self.latest.stop_receipt.is_none_or(|stop| detected >= stop.time)
        {
            return None;
        }
        Some(cut.time)
    }

    pub fn pending_pause(&mut self) -> Option<crate::session::AdmissionBoundary> {
        self.refresh();
        let (cut, _) = self.latest.cutoff?;
        (self.latest.stopped.is_none() && !self.latest.reopened.is_some_and(|(previous, _)| previous == cut)).then_some(cut)
    }

    pub fn pending(&mut self, cut: crate::session::AdmissionBoundary) -> bool {
        self.pending_pause() == Some(cut)
    }

    pub fn try_reopen(&mut self, cut: crate::session::AdmissionBoundary, clock: crate::protocol::ClockOrigin)
        -> Result<Option<Option<super::controller::RecordingStart>>, super::ProbeError> {
        if self.pending(cut) { return Ok(None); }
        if self.latest.stopped == Some(true) { return Err(super::unavailable("The session clock or lifecycle controller failed")); }
        let Some((_, boundary)) = self.latest.reopened.filter(|(previous, _)| *previous == cut) else { return Ok(Some(None)); };
        let open = self.latest.input_opening.filter(|open| open.boundary == boundary)
            .ok_or_else(|| super::unavailable("Missing source for resumed admission"))?;
        Ok(Some(Some(super::controller::RecordingStart { clock, boundary, elevated: open.elevated })))
    }
}

impl Notify {
    pub fn capture_wake(&self) -> Option<Arc<Wake>> { Some(self.0.as_ref()?.capture.clone()) }
    pub fn bind_capture(&self) -> Option<Arc<Wake>> {
        let wake = self.capture_wake()?;
        wake.bind();
        Some(wake)
    }
    pub fn video_wake(&self, id: MonitorId) -> Option<Arc<Wake>> {
        self.0.as_ref()?.slots.iter().find(|slot| slot.id == id).map(|slot| slot.video.clone())
    }
    pub fn connect_capture_prefix(&self, id: MonitorId) -> Option<InputPrefix> {
        self.0.as_ref()?.slots.iter().find(|slot| slot.id == id)?.capture_prefix.take()
    }
    pub fn connect_video_prefix(&self, id: MonitorId) -> Option<InputPrefix> {
        self.0.as_ref()?.slots.iter().find(|slot| slot.id == id)?.video_prefix.take()
    }
    pub fn connect_still_boundaries(&self) -> Option<InputPrefix> {
        self.0.as_ref()?.still_boundaries.take()
    }
    pub fn connect_buffer_boundaries(&self) -> Option<InputPrefix> {
        self.0.as_ref()?.buffer_boundaries.take()
    }
    pub fn publish_suspend_limits(&self, limits: DrainLimits) {
        self.publish_input_boundary(Boundaries { drain_limits: Some(limits), ..Default::default() });
        self.publish_drain_limits(limits);
    }

    pub fn publish_drain_limits(&self, limits: DrainLimits) {
        if let Some(pipeline) = &self.0 {
            for slot in &pipeline.slots {
                Boundaries { drain_limits: Some(limits), ..Default::default() }.publish(&slot.capture_prefix.send);
            }
            Boundaries { drain_limits: Some(limits), ..Default::default() }.publish(&pipeline.still_boundaries.send);
            if let Some(wake) = pipeline.png.get().and_then(Weak::upgrade) { wake.publish(); }
        }
    }

    pub fn publish_input_boundary(&self, event: Boundaries) {
        if let Some(pipeline) = &self.0 {
            event.publish(&pipeline.buffer_boundaries.send);
            self.wake_buffer();
        }
    }
    pub fn input_processed(&self, boundary: crate::session::AdmissionBoundary) {
        self.publish_boundaries(Boundaries { processed: Some(boundary), ..Default::default() });
    }
    pub fn publish_boundaries(&self, mut event: Boundaries) {
        if let Some(pipeline) = &self.0 {
            let source_change = event.source_change.take();
            for slot in &pipeline.slots {
                Boundaries { source_change: source_change.clone(), ..event.clone() }
                    .publish(&slot.capture_prefix.send);
                event.clone().publish(&slot.video_prefix.send);
            }
            if event.processed.is_none() {
                self.publish_input_boundary(Boundaries { source_change, ..event.clone() });
                event.publish(&pipeline.still_boundaries.send);
                if let Some(wake) = pipeline.png.get().and_then(Weak::upgrade) { wake.publish(); }
            }
        }
    }
    pub fn connect_video_boundaries(&self) -> Option<channel::Receiver<(crate::session::AdmissionBoundary, super::controller::PausedVideo)>> {
        let pipeline = self.0.as_ref()?;
        let wake = pipeline.buffer.get()?.upgrade()?;
        // Each selected monitor reports once; reopening requires the input owner to consume this pause.
        let (send, receive) = channel::channel_with_capacity(wake, pipeline.slots.len().max(1));
        pipeline.video_boundaries.set(send).ok()?;
        Some(receive)
    }
    pub fn video_boundary(&self, cutoff: crate::session::AdmissionBoundary, range: super::controller::PausedVideo) {
        if let Some(send) = self.0.as_ref().and_then(|pipeline| pipeline.video_boundaries.get()) {
            send.send((cutoff, range));
        }
    }
    pub fn connect_video_withdrawals(&self, id: MonitorId) -> Option<channel::Receiver<super::video::Withdrawal>> {
        let slot = self.0.as_ref()?.slots.iter().find(|slot| slot.id == id)?;
        let (send, receive) = channel::channel(slot.video.clone());
        slot.withdrawals.set(send).ok()?;
        Some(receive)
    }
    pub fn withdraw_video(&self, withdrawal: super::video::Withdrawal) {
        if let Some(send) = self.0.as_ref().and_then(|pipeline| pipeline.slots.iter()
            .find(|slot| slot.id == withdrawal.id.monitor)).and_then(|slot| slot.withdrawals.get()) {
            send.send(withdrawal);
        }
    }
    pub fn connect_buffer(&self, wake: &Arc<Wake>) {
        if let Some(pipeline) = &self.0 {
            let _ = pipeline.buffer.set(Arc::downgrade(wake));
        }
    }
    pub fn wake_buffer(&self) {
        if let Some(wake) = self.0.as_ref().and_then(|pipeline| pipeline.buffer.get()).and_then(Weak::upgrade) {
            wake.publish();
        }
    }
    pub fn connect_png(&self, wake: &Arc<Wake>) {
        if let Some(pipeline) = &self.0 {
            let _ = pipeline.png.set(Arc::downgrade(wake));
        }
        wake.publish();
    }
    pub fn connect_repair(&self, wake: &Arc<Wake>) {
        if let Some(pipeline) = &self.0 {
            let _ = pipeline.repair.set(Arc::downgrade(wake));
        }
        wake.publish();
    }
    /// Registry/disk changes concern correction owners, not capture lanes.
    pub fn correction_changed(&self) {
        if let Some(pipeline) = &self.0 {
            for endpoint in [&pipeline.png, &pipeline.repair] {
                if let Some(wake) = endpoint.get().and_then(Weak::upgrade) { wake.publish(); }
            }
        }
    }
    pub fn publish(&self, event: Event) {
        if let Some(pipeline) = &self.0 {
            pipeline.capture.publish();
            #[cfg(test)]
            {
                pipeline.pending.offer(event as u32);
                pipeline.wake();
            }
            if matches!(event, Event::Control) {
                for slot in &pipeline.slots { slot.video.publish(); }
                if let Some(wake) = pipeline.buffer.get().and_then(Weak::upgrade) { wake.publish(); }
                if let Some(wake) = pipeline.repair.get().and_then(Weak::upgrade) { wake.publish(); }
            }
            if matches!(event, Event::Control | Event::Policy | Event::Input) {
                if let Some(wake) = pipeline.png.get().and_then(Weak::upgrade) { wake.publish(); }
            }
        }
    }
}

pub(super) use screen_fix_native_observation::fifo::Wake;

// Timestamp and bits are one atomic publication, so coalescing cannot detach
// the diagnostic start time from its notification batch.
#[cfg(test)]
struct Pending {
    word: AtomicU64,
    #[cfg(feature = "dev-log")] origin: Instant,
}
#[cfg(test)]
impl Pending {
    fn new() -> Self { Self { word: AtomicU64::new(0), #[cfg(feature = "dev-log")] origin: Instant::now() } }
    fn offer(&self, bits: u32) {
        #[cfg(feature = "dev-log")]
        let stamp = (self.origin.elapsed().as_micros().min((u64::MAX >> REASON_BITS) as u128) as u64) << REASON_BITS;
        #[cfg(not(feature = "dev-log"))]
        let stamp = 0;
        let _ = self.word.try_update(Ordering::Release, Ordering::Relaxed, |old|
            Some(if old & REASON_MASK == 0 { stamp | u64::from(bits) } else { old | u64::from(bits) }));
    }
    fn bits(&self) -> u32 { (self.word.load(Ordering::Acquire) & REASON_MASK) as u32 }
}

#[cfg(test)]
#[derive(Default)]
struct Mailbox {
    bits: u32,
    #[cfg(feature = "dev-log")] since: Option<Instant>,
    #[cfg(feature = "dev-log")] publish_route_us: u64,
}
#[cfg(test)]
impl Mailbox {
    fn offer(&mut self, bits: u32, #[cfg(feature = "dev-log")] now: Instant, #[cfg(feature = "dev-log")] publish_route_us: u64) -> bool {
        if bits == 0 { return false; }
        let first = self.bits == 0;
        self.bits |= bits;
        #[cfg(feature = "dev-log")]
        { if first { self.since = Some(now); }
          self.publish_route_us = self.publish_route_us.max(publish_route_us); }
        first
    }
}
/// Retain boundary facts from controller startup until the consumer takes its receiver.
struct BoundaryInbox {
    send: channel::Sender<Boundaries>,
    receiver: concurrent_queue::ConcurrentQueue<channel::Receiver<Boundaries>>,
}

impl BoundaryInbox {
    fn new(wake: Arc<Wake>) -> Self {
        let (send, receive) = channel::channel_with_capacity(wake, 1);
        let receiver = concurrent_queue::ConcurrentQueue::bounded(1);
        assert!(receiver.push(receive).is_ok());
        Self { send, receiver }
    }

    fn take(&self) -> Option<InputPrefix> {
        self.receiver.pop().ok().map(InputPrefix::new)
    }
}

struct Slot {
    capture_prefix: BoundaryInbox,
    video_prefix: BoundaryInbox,
    id: MonitorId,
    video: Arc<Wake>,
    withdrawals: OnceLock<channel::Sender<super::video::Withdrawal>>,
    #[cfg(test)]
    owner: Mutex<Option<Thread>>,
    #[cfg(test)]
    mailbox: Mutex<Mailbox>,
    #[cfg(test)]
    deadline: Mutex<Option<Instant>>,
}

pub(super) struct Pipeline {
    still_boundaries: BoundaryInbox,
    buffer_boundaries: BoundaryInbox,
    video_boundaries: OnceLock<channel::Sender<(crate::session::AdmissionBoundary, super::controller::PausedVideo)>>,
    capture: Arc<Wake>,
    slots: Vec<Slot>,
    #[cfg(test)]
    pending: Pending,
    #[cfg(test)]
    stopping: AtomicBool,
    #[cfg(test)]
    dispatcher: OnceLock<Thread>,
    buffer: OnceLock<Weak<Wake>>,
    png: OnceLock<Weak<Wake>>,
    repair: OnceLock<Weak<Wake>>,
}
impl Pipeline {
    pub fn new(ids: impl Iterator<Item = MonitorId>) -> Self {
        let capture = Arc::<Wake>::default();
        let slots = ids.map(|id| {
            let video = Arc::<Wake>::default();
            Slot {
                id, capture_prefix: BoundaryInbox::new(capture.clone()), video_prefix: BoundaryInbox::new(video.clone()),
                video, withdrawals: OnceLock::new(),
                #[cfg(test)] owner: Mutex::new(None),
                #[cfg(test)] mailbox: Mutex::new(Mailbox::default()),
                #[cfg(test)] deadline: Mutex::new(None),
            }
        }).collect();
        Self { still_boundaries: BoundaryInbox::new(Arc::default()), buffer_boundaries: BoundaryInbox::new(Arc::default()), video_boundaries: OnceLock::new(), capture, slots,
            #[cfg(test)] pending: Pending::new(), #[cfg(test)] stopping: AtomicBool::new(false), #[cfg(test)] dispatcher: OnceLock::new(), buffer: OnceLock::new(), png: OnceLock::new(), repair: OnceLock::new() }
    }
    #[cfg(test)]
    fn wake(&self) {
        // unpark retains a token if publication precedes park. No reset race, no polling.
        if let Some(dispatcher) = self.dispatcher.get() { dispatcher.unpark(); }
    }
    pub fn notifier(self: &Arc<Self>) -> Notify { Notify(Some(self.clone())) }
    #[cfg(test)]
    pub fn register(self: &Arc<Self>, id: MonitorId) -> Result<Owner, &'static str> {
        let index = self.slots.iter().position(|slot| slot.id == id).ok_or("unknown pipeline monitor")?;
        let slot = &self.slots[index];
        let mut owner = slot.owner.lock().unwrap_or_else(PoisonError::into_inner);
        if owner.is_some() { return Err("pipeline monitor already has an owner"); }
        *owner = Some(thread::current());
        drop(owner);
        // Initial state is reread even if publishers ran before registration.
        self.notifier().publish(Event::Control);
        Ok(Owner { pipeline: self.clone(), index, #[cfg(feature = "dev-log")] metrics: std::cell::RefCell::new(Metrics::default()) })
    }
    #[cfg(test)]
    fn dispatch(&self, now: Instant, cursor: &mut usize) -> Option<Instant> {
        let batch = self.pending.word.swap(0, Ordering::AcqRel);
        let bits = (batch & REASON_MASK) as u32;
        #[cfg(feature = "dev-log")]
        let publish_route_us = if bits == 0 { 0 } else {
            (self.pending.origin.elapsed().as_micros().min(u64::MAX as u128) as u64).saturating_sub(batch >> REASON_BITS)
        };
        let mut next = None;
        for offset in 0..self.slots.len() {
            let index = (*cursor + offset) % self.slots.len();
            let slot = &self.slots[index];
            let mut deadline = slot.deadline.lock().unwrap_or_else(PoisonError::into_inner);
            let expired = deadline.is_some_and(|at| at <= now);
            if expired { *deadline = None; }
            if let Some(at) = *deadline { next = Some(next.map_or(at, |old: Instant| old.min(at))); }
            drop(deadline);
            let reasons = bits | if expired { DEADLINE } else { 0 };
            if reasons != 0 {
                // The guard covers registration/removal only; never native work.
                let owner = slot.owner.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(owner) = owner.as_ref() {
                    let first = slot.mailbox.lock().unwrap_or_else(PoisonError::into_inner).offer(reasons, #[cfg(feature = "dev-log")] now, #[cfg(feature = "dev-log")] publish_route_us);
                    if first { owner.unpark(); }
                }
            }
        }
        if !self.slots.is_empty() { *cursor = (*cursor + 1) % self.slots.len(); }
        next
    }
}

/// One coalescing readiness mailbox per configured capture owner. No images here.
#[cfg(test)]
pub(super) struct Owner {
    pipeline: Arc<Pipeline>, index: usize,
    #[cfg(feature = "dev-log")] metrics: std::cell::RefCell<Metrics>,
}
#[cfg(all(test, feature = "dev-log"))]
#[derive(Default)]
struct Metrics { count: u64, reasons: u32, publish_route_max_us: u64, route_service_max_us: u128, last: Option<Instant> }
#[cfg(all(test, feature = "dev-log"))]
impl Metrics {
    fn flush(&mut self, monitor: MonitorId) {
        if self.count == 0 { return; }
        crate::devlog::devlog!("pipeline", "monitor={} serviced={} reasons={} publish_route_max_us={} route_service_max_us={}",
            monitor.0, self.count, self.reasons, self.publish_route_max_us, self.route_service_max_us);
        self.count = 0; self.reasons = 0; self.publish_route_max_us = 0; self.route_service_max_us = 0;
        self.last = Some(Instant::now());
    }
}
#[cfg(test)]
impl Owner {
    #[cfg(test)]
    pub fn ready_bits(&self) -> u32 {
        self.pipeline.slots[self.index].mailbox.lock().unwrap_or_else(PoisonError::into_inner).bits
    }
    pub fn has_events(&self) -> bool {
        self.pipeline.slots[self.index].mailbox.lock().unwrap_or_else(PoisonError::into_inner).bits != 0
    }
    pub fn wait(&self, deadline: Option<Instant>) {
        self.deadline(deadline);
        // A foreign wait may have consumed the park token. Readiness is still
        // retained in the mailbox; do not clear it until the next service pass.
        if self.has_events() { return; }
        match deadline {
            Some(at) => thread::park_timeout(at.saturating_duration_since(Instant::now())),
            None => thread::park(),
        }
    }
    pub fn service(&self) {
        let _ = self.consume();
    }
    // Read and clear are one transaction; observing then clearing separately
    // could erase a reason published between those operations.
    fn consume(&self) -> u32 {
        let mut mailbox = self.pipeline.slots[self.index].mailbox.lock().unwrap_or_else(PoisonError::into_inner);
        let _reasons = std::mem::take(&mut mailbox.bits);
        #[cfg(feature = "dev-log")]
        let timing = (mailbox.since.take(), std::mem::take(&mut mailbox.publish_route_us));
        drop(mailbox);
        #[cfg(feature = "dev-log")]
        if _reasons != 0 {
            let mut metrics = self.metrics.borrow_mut();
            metrics.count = metrics.count.saturating_add(1); metrics.reasons |= _reasons;
            metrics.publish_route_max_us = metrics.publish_route_max_us.max(timing.1);
            metrics.route_service_max_us = metrics.route_service_max_us.max(timing.0.map_or(0, |at| at.elapsed().as_micros()));
            if metrics.last.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(1)) {
                metrics.flush(self.pipeline.slots[self.index].id);
            }
        }
        // Existing owner rereads authoritative state after consuming readiness.
        _reasons
    }
    #[cfg(test)]
    pub fn wait_reasons(&self, required: u32, deadline: Instant) -> Result<u32, ()> {
        self.wait_reasons_with(required, deadline, Instant::now, thread::park_timeout)
    }
    #[cfg(test)]
    fn wait_reasons_with(
        &self, required: u32, deadline: Instant,
        mut now: impl FnMut() -> Instant, mut park: impl FnMut(std::time::Duration),
    ) -> Result<u32, ()> {
        let mut seen = 0;
        loop {
            // Check before accepting readiness, including after a timed-out park.
            if now() >= deadline { return Err(()); }
            seen |= self.consume();
            if now() >= deadline { return Err(()); }
            if seen & required == required { return Ok(seen); }
            let left = deadline.saturating_duration_since(now());
            if left.is_zero() { return Err(()); }
            // Every reason was consumed. A later offer either leaves an unpark
            // token before this park, or wakes it; unrelated bits cannot mask it.
            park(left);
        }
    }
    pub fn deadline(&self, at: Option<Instant>) {
        let mut deadline = self.pipeline.slots[self.index].deadline.lock().unwrap_or_else(PoisonError::into_inner);
        if *deadline != at {
            *deadline = at;
            drop(deadline);
            self.pipeline.wake();
        }
    }
}
#[cfg(test)]
impl Drop for Owner {
    fn drop(&mut self) {
        let slot = &self.pipeline.slots[self.index];
        let mut owner = slot.owner.lock().unwrap_or_else(PoisonError::into_inner);
        *owner = None;
        *slot.mailbox.lock().unwrap_or_else(PoisonError::into_inner) = Mailbox::default();
        *slot.deadline.lock().unwrap_or_else(PoisonError::into_inner) = None;
        drop(owner);
        self.pipeline.wake();
        #[cfg(feature = "dev-log")]
        self.metrics.borrow_mut().flush(slot.id);
    }
}

#[cfg(test)]
pub(super) struct Dispatcher { pub pipeline: Arc<Pipeline>, thread: Option<JoinHandle<()>> }
#[cfg(test)]
impl Dispatcher {
    pub fn start(ids: impl Iterator<Item = MonitorId>) -> io::Result<Self> {
        Self::start_inner(ids, #[cfg(test)] TestHooks::default())
    }
    fn start_inner(ids: impl Iterator<Item = MonitorId>, #[cfg(test)] mut hooks: TestHooks) -> io::Result<Self> {
        let pipeline = Arc::new(Pipeline::new(ids));
        let owned = pipeline.clone();
        let thread = thread::Builder::new().name("recording-pipeline-dispatcher".into()).spawn(crate::devlog::inherit(move || {
            let _ = owned.dispatcher.set(thread::current());
            #[cfg(test)]
            if let Some(gate) = hooks.before_dispatch.take() { gate.wait(); }
            let mut cursor = 0;
            while !owned.stopping.load(Ordering::Acquire) {
                let next = owned.dispatch(Instant::now(), &mut cursor);
                if owned.pending.bits() != 0 { continue; }
                if owned.stopping.load(Ordering::Acquire) { break; }
                #[cfg(test)]
                if let Some(gate) = hooks.before_wait.take() { gate.wait(); }
                match next {
                    Some(at) => thread::park_timeout(at.saturating_duration_since(Instant::now())),
                    None => thread::park(),
                }
            }
        }))?;
        Ok(Self { pipeline, thread: Some(thread) })
    }
}
#[cfg(test)]
impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.pipeline.stopping.store(true, Ordering::Release);
        self.pipeline.wake();
        // Recording owner teardown, never dispatcher/callback/native worker code.
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestHooks { before_dispatch: Option<TestGate>, before_wait: Option<TestGate> }
#[cfg(test)]
struct TestGate { arrived: std::sync::mpsc::SyncSender<()>, resume: Arc<TestResume> }
#[cfg(test)]
#[derive(Default)]
struct TestResume { released: Mutex<bool>, changed: std::sync::Condvar }
#[cfg(test)]
impl TestResume {
    fn release(&self) {
        *self.released.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }
    fn wait(&self) {
        let released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.changed.wait_while(released, |released| !*released)
            .unwrap_or_else(PoisonError::into_inner));
    }
}
#[cfg(test)]
impl TestGate {
    fn wait(self) {
        // Never recv/park here: a channel wait can consume the production
        // dispatcher's unpark token. Windows Condvar uses a separate OS wait.
        let _ = self.arrived.try_send(());
        self.resume.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn capture_keeps_notifications_before_binding_and_during_service() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1), MonitorId(2)].into_iter()));
        let notify = pipeline.notifier();
        notify.publish(Event::Wgc);
        let capture = notify.bind_capture().unwrap();
        assert!(capture.take());
        notify.publish(Event::Gpu);
        notify.publish(Event::Control);
        assert!(capture.take());
        assert!(!capture.take());
    }

    #[test]
    fn event_router_wgc_bit_does_not_overlap_diagnostic_stamp() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        pipeline.notifier().publish(Event::Wgc);
        assert_eq!(pipeline.pending.bits(), Event::Control as u32 | Event::Wgc as u32);
        pipeline.dispatch(Instant::now(), &mut 0);
        assert_eq!(owner.ready_bits(), Event::Control as u32 | Event::Wgc as u32);
        owner.service();
        assert_eq!(pipeline.pending.bits(), 0);
    }
    #[test]
    fn event_router_coalesces_without_consuming_control() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1), MonitorId(2)].into_iter()));
        let first = pipeline.register(MonitorId(1)).unwrap();
        let second = pipeline.register(MonitorId(2)).unwrap();
        for _ in 0..100 { pipeline.notifier().publish(Event::Input); }
        pipeline.notifier().publish(Event::Control);
        let mut cursor = 0;
        pipeline.dispatch(Instant::now(), &mut cursor);
        assert_eq!(cursor, 1);
        for slot in &pipeline.slots {
            assert_eq!(slot.mailbox.lock().unwrap().bits, Event::Control as u32 | Event::Input as u32);
        }
        first.service(); second.service();
        pipeline.dispatch(Instant::now(), &mut cursor);
        assert_eq!(cursor, 0);
        assert!(pipeline.slots.iter().all(|slot| slot.mailbox.lock().unwrap().bits == 0));
    }
    #[test]
    fn event_router_deadline_is_absolute_replaced_and_fires_once() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        let now = Instant::now(); let due = now + Duration::from_secs(2);
        let mut cursor = 0;
        pipeline.dispatch(now, &mut cursor); owner.service();
        owner.deadline(Some(now + Duration::from_secs(1)));
        owner.deadline(Some(due));
        assert_eq!(pipeline.dispatch(now + Duration::from_secs(1), &mut cursor), Some(due));
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, 0);
        assert_eq!(pipeline.dispatch(due, &mut cursor), None);
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, DEADLINE);
        owner.service();
        pipeline.dispatch(due + Duration::from_secs(10), &mut cursor);
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, 0);
        owner.deadline(Some(due)); owner.deadline(None);
        assert_eq!(pipeline.dispatch(due, &mut cursor), None);
    }
    #[test]
    fn event_router_publication_after_drain_is_not_erased() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap(); let mut cursor = 0;
        pipeline.dispatch(Instant::now(), &mut cursor); owner.service();
        pipeline.notifier().publish(Event::Policy); // between drain and wait
        assert_ne!(pipeline.pending.bits(), 0);
        pipeline.dispatch(Instant::now(), &mut cursor);
        assert_eq!(pipeline.slots[0].mailbox.lock().unwrap().bits, Event::Policy as u32);
        drop(owner);
        assert!(pipeline.register(MonitorId(1)).is_ok());
        assert!(pipeline.register(MonitorId(99)).is_err());
    }
    #[test]
    fn event_router_wait_consumes_control_before_later_video() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        pipeline.dispatch(Instant::now(), &mut 0); // Control already occupies mailbox.
        let now = Instant::now();
        let mut parks = 0;
        let seen = owner.wait_reasons_with(Event::Video as u32, now + Duration::from_secs(1), || now, |_| {
            parks += 1;
            assert_eq!(parks, 1, "Video required a second wait");
            assert_eq!(owner.ready_bits(), 0, "Control was left in mailbox before parking");
            // Exact consume-to-park boundary, no scheduler timing assumptions.
            pipeline.notifier().publish(Event::Video);
            pipeline.dispatch(now, &mut 0);
        }).unwrap();
        assert_eq!(parks, 1);
        assert_eq!(seen, Event::Control as u32 | Event::Video as u32);
        assert_eq!(owner.ready_bits(), 0);
    }

    #[test]
    fn event_router_wait_keeps_coalesced_reasons_without_parking() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        pipeline.notifier().publish(Event::Video);
        let now = Instant::now();
        pipeline.dispatch(now, &mut 0);
        let seen = owner.wait_reasons_with(Event::Video as u32, now + Duration::from_secs(1), || now,
            |_| panic!("already coalesced Video must not park")).unwrap();
        assert_eq!(seen, Event::Control as u32 | Event::Video as u32);
        assert_eq!(owner.ready_bits(), 0);
    }

    #[test]
    fn event_router_wait_rejects_ready_bits_at_timeout() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let owner = pipeline.register(MonitorId(1)).unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        let clock = std::cell::Cell::new(start);
        pipeline.dispatch(start, &mut 0);
        let result = owner.wait_reasons_with(Event::Video as u32, deadline, || clock.get(), |_| {
            // Reproduce the old false green: Video exists when timeout returns.
            pipeline.notifier().publish(Event::Video);
            pipeline.dispatch(start, &mut 0);
            clock.set(deadline);
        });
        assert!(result.is_err(), "late Video hid the expired deadline");
        assert_eq!(owner.ready_bits(), Event::Video as u32);
        assert!(owner.wait_reasons_with(Event::Video as u32, deadline, || deadline,
            |_| panic!("expired wait must not park")).is_err());
    }

    struct ReleaseGate(Arc<TestResume>);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            // Declared after Dispatcher: unblock its test hook before join on unwind.
            self.0.release();
        }
    }
    fn gate() -> (TestGate, std::sync::mpsc::Receiver<()>, Arc<TestResume>) {
        let (arrived, wait) = std::sync::mpsc::sync_channel(1);
        let resume = Arc::new(TestResume::default());
        (TestGate { arrived, resume: resume.clone() }, wait, resume)
    }
    fn await_bits(owner: &Owner, required: u32) -> u32 {
        owner.wait_reasons(required, Instant::now() + Duration::from_secs(3))
            .expect("dispatcher did not route readiness before the deadline")
    }

    #[test]
    fn event_router_real_publish_between_drain_and_park() {
        let (hook, arrived, resume) = gate();
        let dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
            TestHooks { before_wait: Some(hook), ..Default::default() }).unwrap();
        let resume = ReleaseGate(resume);
        arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        let owner = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        dispatcher.pipeline.notifier().publish(Event::Policy);
        resume.0.release();
        await_bits(&owner, Event::Control as u32 | Event::Policy as u32);
        drop(owner); drop(dispatcher);
    }
    #[test]
    fn event_router_real_deadline_change_before_sleep_and_stop() {
        let (hook, arrived, resume) = gate();
        let dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
            TestHooks { before_wait: Some(hook), ..Default::default() }).unwrap();
        let resume = ReleaseGate(resume);
        arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        let owner = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        owner.deadline(Some(Instant::now() + Duration::from_secs(3600)));
        owner.deadline(Some(Instant::now()));
        resume.0.release();
        await_bits(&owner, DEADLINE);
        assert!(dispatcher.pipeline.slots[0].deadline.lock().unwrap().is_none());
        drop(owner); drop(dispatcher); // must wake an otherwise idle dispatcher
    }
    #[test]
    fn event_router_real_startup_and_reregistration() {
        let (hook, arrived, resume) = gate();
        let dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
            TestHooks { before_dispatch: Some(hook), ..Default::default() }).unwrap();
        let resume = ReleaseGate(resume);
        arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        let old = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        assert!(dispatcher.pipeline.register(MonitorId(1)).is_err());
        old.deadline(Some(Instant::now()));
        drop(old);
        let owner = dispatcher.pipeline.register(MonitorId(1)).unwrap();
        dispatcher.pipeline.notifier().publish(Event::Input);
        resume.0.release();
        let seen = await_bits(&owner, Event::Control as u32 | Event::Input as u32);
        assert_eq!(seen & DEADLINE, 0, "stale deadline was delivered to the new registration");
        drop(owner); drop(dispatcher);
    }

    #[test]
    fn event_router_gate_releases_before_join_on_test_panic() {
        let failed = std::panic::catch_unwind(|| {
            let (hook, arrived, resume) = gate();
            let _dispatcher = Dispatcher::start_inner([MonitorId(1)].into_iter(),
                TestHooks { before_wait: Some(hook), ..Default::default() }).unwrap();
            let _release = ReleaseGate(resume);
            arrived.recv_timeout(Duration::from_secs(3)).unwrap();
            panic!("injected test failure before gate release");
        });
        assert!(failed.is_err()); // catch returns only after Dispatcher::drop joined
    }

}

#[cfg(test)]
mod event_wait_tests {
    use super::*;
    #[test]
    fn event_router_png_latch_survives_consumed_park_token() {
        let wake = Wake::default();
        wake.publish(); // publication before binding is retained
        wake.bind();
        assert!(wake.take());
        wake.publish();
        // Simulate an unrelated library consuming the OS/Rust park token.
        thread::park_timeout(std::time::Duration::ZERO);
        // Bound the wait so a lost latch fails the assertion instead of hanging the suite.
        wake.wait(Some(std::time::Instant::now() + std::time::Duration::from_secs(1)));
        assert!(wake.take());
        assert!(!wake.take());
    }
    #[test]
    fn event_router_png_and_gpu_reasons_do_not_overlap_stamp() {
        let pending = Pending::new();
        pending.offer(Event::Gpu as u32);
        pending.offer(Event::Png as u32);
        assert_eq!(pending.bits(), Event::Gpu as u32 | Event::Png as u32);
    }
    #[test]
    fn event_router_control_wakes_connected_png_owner() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let wake = Arc::new(Wake::default());
        let notify = pipeline.notifier();
        notify.connect_png(&wake);
        assert!(wake.take());
        for event in [Event::Control, Event::Policy, Event::Input] {
            notify.publish(event);
            assert!(wake.take());
        }
        notify.publish(Event::Gpu);
        assert!(!wake.take());
    }
    #[test]
    fn capture_limits_follow_suspend_release_and_survive_input_completion() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1), MonitorId(2)].into_iter()));
        let notify = pipeline.notifier();
        let now = Instant::now();
        let cutoff = crate::session::AdmissionBoundary {
            epoch: crate::protocol::AdmissionEpoch(1), time: crate::protocol::SessionTimeUs(1),
            qpc: crate::protocol::QpcTick(1),
        };
        let suspend = DrainLimits { forced: Some(now), ..Default::default() };
        notify.publish_suspend_limits(suspend);
        let mut input = notify.connect_buffer_boundaries().unwrap();
        assert_eq!(input.latest_limits(), suspend);
        let mut first = notify.connect_capture_prefix(MonitorId(1)).unwrap();
        assert_eq!(first.drain_state(cutoff).ok(), Some((false, suspend)));
        notify.publish_suspend_limits(DrainLimits::default());
        assert_eq!(input.latest_limits(), DrainLimits::default());
        let mut second = notify.connect_capture_prefix(MonitorId(2)).unwrap();
        assert_eq!(first.drain_state(cutoff).ok(), Some((false, DrainLimits::default())));
        assert_eq!(second.drain_state(cutoff).ok(), Some((false, DrainLimits::default())));

        let stop = DrainLimits { stop: Some(now), segment: Some(now), finalization: Some(now), forced: None };
        notify.publish_boundaries(Boundaries {
            stopped: Some(false), stop_receipt: Some(cutoff), drain_limits: Some(stop), ..Default::default()
        });
        notify.input_processed(cutoff);
        assert!(matches!(input.stopped(), Ok(true)));
        assert_eq!(input.latest_limits(), stop);
        for id in [MonitorId(1), MonitorId(2)] {
            let mut video = notify.connect_video_prefix(id).unwrap();
            assert!(matches!(video.input_processed(cutoff), Ok(true)));
            assert_eq!(video.latest_limits().segment, stop.segment);
        }
        assert_eq!(input.stop_receipt(), Some(cutoff));
        let extended = DrainLimits { finalization: Some(now + std::time::Duration::from_secs(10)), ..stop };
        let png = Arc::new(Wake::default());
        notify.connect_png(&png);
        png.take();
        notify.publish_drain_limits(extended);
        assert!(png.take());
        let mut stills = notify.connect_still_boundaries().unwrap();
        assert_eq!(stills.latest_limits(), extended);
        assert_eq!(stills.stop_receipt(), Some(cutoff));
        for prefix in [&mut first, &mut second] {
            assert!(matches!(prefix.input_processed(cutoff), Ok(true)));
            assert_eq!(prefix.stop_receipt(), Some(cutoff));
            assert_eq!(prefix.drain_state(cutoff).ok(), Some((true, extended)));
        }
    }

    #[test]
    fn video_receives_stop_cutoff_before_input_finishes() {
        use crate::protocol::{AdmissionEpoch, QpcTick, SessionTimeUs};
        use crate::session::AdmissionBoundary;
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let notify = pipeline.notifier();
        let mut video = notify.connect_video_prefix(MonitorId(1)).unwrap();
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(0) };
        let cutoff = AdmissionBoundary { qpc: QpcTick(15), time: SessionTimeUs(5), ..opening };
        let stopped = AdmissionBoundary { qpc: QpcTick(20), time: SessionTimeUs(10), ..opening };
        let mut capture = notify.connect_capture_prefix(MonitorId(1)).unwrap();
        let clock = crate::protocol::ClockOrigin { origin_qpc: opening.qpc,
            qpc_frequency: crate::protocol::QpcFrequency(std::num::NonZeroU64::MIN) };
        let receipt = super::super::controller::Receipt { boundary: opening, clock, qpc: cutoff.qpc, tick_anchor: None };
        notify.publish_boundaries(Boundaries { input_opening: Some(receipt.into()), ..Default::default() });
        notify.publish_boundaries(Boundaries { cutoff: Some((cutoff, receipt.into())), stop_receipt: Some(stopped), stopped: Some(false), ..Default::default() });
        for prefix in [&mut video, &mut capture] {
            let start = prefix.wait_for_start(|| Some(clock)).ok().flatten().unwrap();
            assert_eq!((start.boundary, start.clock), (opening, clock));
        }
        assert_eq!(video.epoch_cutoff(opening, "missing cutoff").ok(), Some(Some(cutoff)));
        let closing = capture.closing_receipt(cutoff, Some(clock)).ok().unwrap();
        assert_eq!((closing.boundary, closing.qpc, closing.clock), (opening, cutoff.qpc, clock));
        assert!(capture.closing_receipt(stopped, Some(clock)).is_err());
        assert_eq!(capture.stop_receipt(), Some(stopped));
        assert_eq!(capture.epoch_cutoff(opening, "missing cutoff").ok(), Some(Some(cutoff)));
        assert_eq!(video.stop_receipt(), Some(stopped));
        assert_ne!(video.stop_receipt(), Some(cutoff));
        assert!(matches!(video.input_processed(cutoff), Ok(false)));
        notify.input_processed(cutoff);
        assert!(matches!(video.input_processed(cutoff), Ok(true)));
    }

    #[test]
    fn cancelled_preparation_cannot_return_after_a_boundary_merge() {
        use crate::protocol::AdmissionEpoch;
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let notify = pipeline.notifier();
        let mut input = notify.connect_buffer_boundaries().unwrap();
        let prepare = |epoch| notify.publish_input_boundary(Boundaries {
            preparation: Some(Arc::new(crate::platform::windows::controller::SourcePreparation {
                epoch: AdmissionEpoch(epoch), startup: None, pending: std::sync::Weak::new(),
            })), ..Default::default()
        });
        prepare(1);
        assert_eq!(input.source_preparation().unwrap().epoch, AdmissionEpoch(1));
        notify.publish_input_boundary(Boundaries { cancelled_preparation: Some(AdmissionEpoch(1)), ..Default::default() });
        prepare(1);
        assert!(input.source_preparation().is_none());
        prepare(2);
        notify.publish_input_boundary(Boundaries { cancelled_preparation: Some(AdmissionEpoch(1)), ..Default::default() });
        assert_eq!(input.source_preparation().unwrap().epoch, AdmissionEpoch(2));
        let epoch = AdmissionEpoch(2);
        assert!(input.authorizes_collector(epoch));
        assert!(!input.source_active(epoch, true));
        let boundary = crate::session::AdmissionBoundary {
            epoch, qpc: crate::protocol::QpcTick(10), time: crate::protocol::SessionTimeUs(0),
        };
        let open = InputOpening { boundary, elevated: true, tick_anchor: None };
        notify.publish_boundaries(Boundaries {
            cancelled_preparation: Some(epoch), input_opening: Some(open), ..Default::default()
        });
        assert!(input.authorizes_collector(epoch));
        assert!(input.source_active(epoch, true));
        assert!(!input.source_active(epoch, false));
        assert!(input.source_preparation().is_none());
        prepare(2);
        notify.publish_boundaries(Boundaries { cutoff: Some((boundary, open)), ..Default::default() });
        assert!(!input.authorizes_collector(epoch));
        assert!(!input.source_active(epoch, true));
        prepare(3);
        assert!(input.authorizes_collector(AdmissionEpoch(3)));
        assert!(!input.authorizes_collector(AdmissionEpoch(4)));
        assert!(!input.authorizes_collector(epoch));
        notify.publish_input_boundary(Boundaries { stopped: Some(false), ..Default::default() });
        assert!(input.source_preparation().is_none());
        assert!(!input.authorizes_collector(AdmissionEpoch(3)));
    }

    #[test]
    fn drained_boundary_input_requires_a_terminal_status() {
        use crate::protocol::{AdmissionEpoch, ClockOrigin, QpcFrequency, QpcTick, SessionTimeUs};
        use crate::session::AdmissionBoundary;
        let cut = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(20), time: SessionTimeUs(10) };
        let clock = ClockOrigin { origin_qpc: QpcTick(10), qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN) };
        for terminal in [None, Some(false), Some(true)] {
            let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
            let notify = pipeline.notifier();
            let mut video = notify.connect_video_prefix(MonitorId(1)).unwrap();
            let mut capture = notify.connect_capture_prefix(MonitorId(1)).unwrap();
            // Pause followed by Input completion. Close the full inbox before the owners read it.
            let open = InputOpening { boundary: AdmissionBoundary { qpc: clock.origin_qpc, time: SessionTimeUs(0), ..cut },
                tick_anchor: None, elevated: false };
            notify.publish_boundaries(Boundaries { input_opening: Some(open), ..Default::default() });
            notify.publish_boundaries(Boundaries { cutoff: Some((cut, open)), ..Default::default() });
            // Repeat completion beyond the old six-message inbox before either reader runs.
            for _ in 0..8 { notify.input_processed(cut); }
            if let Some(stopped) = terminal {
                notify.publish_boundaries(Boundaries { stopped: Some(stopped), stop_receipt: Some(cut), ..Default::default() });
            } else {
                notify.input_processed(cut);
            }
            drop(notify);
            drop(pipeline);
            for prefix in [&mut video, &mut capture] {
                assert!(matches!(prefix.input_processed(cut), Ok(true)));
                if terminal == Some(false) {
                    assert!(matches!(prefix.try_reopen(cut, clock), Ok(Some(None))));
                    assert_eq!(prefix.stop_receipt(), Some(cut));
                    let start = prefix.wait_for_start(|| Some(clock)).unwrap_or_else(|e| panic!("{e}")).unwrap();
                    assert_eq!(start.boundary, open.boundary);
                    assert_eq!(prefix.epoch_cutoff(open.boundary, "missing cutoff").ok(), Some(Some(cut)));
                } else {
                    assert!(prefix.try_reopen(cut, clock).is_err());
                    assert!(prefix.admission(cut.qpc, || Some(clock)).is_err());
                }
            }
        }
    }

    #[test]
    fn stop_waits_for_input_only_while_its_sender_can_still_publish() {
        use crate::protocol::{AdmissionEpoch, QpcTick, SessionTimeUs};
        let boundary = crate::session::AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(20), time: SessionTimeUs(10) };
        for clock_failed in [false, true] {
            let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
            let notify = pipeline.notifier();
            let mut video = notify.connect_video_prefix(MonitorId(1)).unwrap();
            let mut capture = notify.connect_capture_prefix(MonitorId(1)).unwrap();
            notify.publish_boundaries(Boundaries { stopped: Some(false), stop_receipt: Some(boundary), ..Default::default() });
            for prefix in [&mut video, &mut capture] {
                assert!(matches!(prefix.input_processed(boundary), Ok(false)));
            }
            if clock_failed {
                notify.publish_boundaries(Boundaries { stopped: Some(true), ..Default::default() });
                for prefix in [&mut video, &mut capture] {
                    assert!(prefix.input_processed(boundary).is_err());
                }
            }
            drop(notify);
            drop(pipeline);
            for prefix in [&mut video, &mut capture] {
                assert!(prefix.input_processed(boundary).is_err());
                assert_eq!(prefix.stop_receipt(), Some(boundary));
            }
        }
    }

    #[test]
    fn pre_start_stop_needs_no_origin_and_clock_failure_is_reported() {
        for (terminal, disconnect) in [
            (Some(false), false), (Some(true), false),
            (Some(false), true), (Some(true), true), (None, true),
        ] {
            let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
            let notify = pipeline.notifier();
            let mut video = notify.connect_video_prefix(MonitorId(1)).unwrap();
            let mut capture = notify.connect_capture_prefix(MonitorId(1)).unwrap();
            // Occupy both single-slot inboxes before Stop or unexpected closure.
            let epoch = crate::protocol::AdmissionEpoch(1);
            notify.publish_boundaries(Boundaries { cancelled_preparation: Some(epoch), ..Default::default() });
            if terminal.is_some() {
                notify.publish_boundaries(Boundaries { stopped: terminal, ..Default::default() });
            }
            if disconnect {
                drop(notify);
                drop(pipeline);
            }
            for prefix in [&mut video, &mut capture] {
                let result = prefix.wait_for_start(|| panic!("no origin before Start"));
                assert_eq!(prefix.latest.cancelled_preparation, Some(epoch));
                if terminal == Some(false) {
                    assert!(matches!(result, Ok(None)));
                    assert!(matches!(prefix.stopped(), Ok(true)));
                } else {
                    assert!(result.is_err());
                    assert!(prefix.stopped().is_err());
                }
            }
        }
    }

    #[test]
    fn stop_during_pause_keeps_the_closing_message_tick_anchor() {
        use crate::protocol::{AdmissionEpoch, ClockOrigin, MessageTickAnchor, QpcFrequency, QpcTick, SessionTimeUs};
        use crate::session::AdmissionBoundary;
        use super::super::controller::Receipt;
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let notify = pipeline.notifier();
        let mut prefix = notify.connect_capture_prefix(MonitorId(1)).unwrap();
        let mut stills = notify.connect_still_boundaries().unwrap();
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(0) };
        let cut = AdmissionBoundary { qpc: QpcTick(20), time: SessionTimeUs(10), ..opening };
        let clock = ClockOrigin { origin_qpc: opening.qpc, qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN) };
        let anchor = MessageTickAnchor { qpc: opening.qpc, tick64_ms: 10, qpc_bracket_ticks: 1 };
        let receipt = Receipt { clock, qpc: cut.qpc, boundary: opening, tick_anchor: Some(anchor) };
        notify.publish_boundaries(Boundaries { input_opening: Some(Receipt { qpc: opening.qpc, ..receipt }.into()), ..Default::default() });
        stills.refresh();
        assert_eq!(stills.pending_pause(), None);
        notify.publish_boundaries(Boundaries { cutoff: Some((cut, receipt.into())), ..Default::default() });
        assert_eq!(stills.pending_pause(), Some(cut));
        let later = MessageTickAnchor { qpc: QpcTick(30), tick64_ms: 30, ..anchor };
        notify.publish_boundaries(Boundaries { cutoff: Some((cut, Receipt { tick_anchor: Some(later), ..receipt }.into())),
            stopped: Some(false), ..Default::default() });
        assert_eq!(stills.pending_pause(), None);
        assert_eq!(prefix.closing_receipt(cut, Some(clock)).ok().unwrap().tick_anchor, Some(anchor));
    }

    #[test]
    fn input_observes_clock_updates_pause_resume_and_terminal_failure() {
        use super::super::controller::{Admission, Receipt};
        use crate::protocol::{AdmissionEpoch, ClockOrigin, MessageTickAnchor, QpcFrequency, QpcTick, SessionTimeUs};
        use crate::session::AdmissionBoundary;
        let pipeline = Arc::new(Pipeline::new(std::iter::empty()));
        let notify = pipeline.notifier();
        let wake = Arc::default();
        notify.connect_buffer(&wake);
        let mut input = notify.connect_buffer_boundaries().unwrap();
        let at = QpcTick(100);
        assert!(matches!(input.admission(at, || None), Ok(Admission::Starting)));
        assert!(input.starting());
        let boundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(0) };
        let clock = ClockOrigin { origin_qpc: boundary.qpc, qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN) };
        let receipt = Receipt { clock, boundary, qpc: boundary.qpc, tick_anchor: None };
        notify.publish_input_boundary(Boundaries { input_opening: Some(receipt.into()), ..Default::default() });
        assert!(!input.starting());
        let anchor = MessageTickAnchor { qpc: QpcTick(15), tick64_ms: 15, qpc_bracket_ticks: 1 };
        let updated = Receipt { tick_anchor: Some(anchor), ..receipt };
        notify.publish_input_boundary(Boundaries { input_opening: Some(updated.into()), ..Default::default() });
        assert!(matches!(input.admission(at, || Some(clock)), Ok(Admission::Open(r)) if r.qpc == at && r.clock == clock && r.tick_anchor == Some(anchor)));
        let cut = AdmissionBoundary { qpc: QpcTick(20), ..boundary };
        notify.publish_boundaries(Boundaries { cutoff: Some((cut, Receipt { qpc: cut.qpc, ..updated }.into())), ..Default::default() });
        assert!(matches!(input.admission(at, || Some(clock)), Ok(Admission::Closed(Some(c))) if c == cut));
        assert!(matches!(input.after_source_service(updated, at), Ok(std::ops::ControlFlow::Break(Some(c))) if c == cut));
        assert!(input.pending(cut));
        let next = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(30), ..boundary };
        notify.publish_boundaries(Boundaries { input_opening: Some(InputOpening { elevated: true, ..Receipt { boundary: next, ..updated }.into() }),
            reopened: Some((cut, next)), ..Default::default() });
        assert!(matches!(input.admission(at, || Some(clock)), Ok(Admission::Open(r)) if r.boundary == next));
        assert!(!input.pending(cut));
        let next_cut = AdmissionBoundary { qpc: QpcTick(45), ..next };
        notify.publish_boundaries(Boundaries { cutoff: Some((next_cut, Receipt { qpc: next_cut.qpc, boundary: next, ..updated }.into())), ..Default::default() });
        assert_eq!(input.epoch_cutoff(boundary, "missing first cutoff").ok(), Some(Some(cut)));
        assert_eq!(input.epoch_cutoff(next, "missing second cutoff").ok(), Some(Some(next_cut)));
        let resumed = input.try_reopen(cut, clock).ok().flatten().flatten().unwrap();
        assert_eq!(resumed.boundary, next);
        assert!(resumed.elevated);
        assert_eq!(input.source_opening(next).ok().map(|open| open.elevated), Some(true));
        assert!(input.source_opening(boundary).is_err());
        assert_eq!(input.withdrawal_cutoff(boundary.epoch, at), cut.qpc);
        assert_eq!(input.withdrawal_cutoff(next.epoch, at), next_cut.qpc);
        assert_eq!(input.withdrawal_cutoff(AdmissionEpoch(3), at), at);
        notify.publish_input_boundary(Boundaries { input_opening: Some(updated.into()), ..Default::default() });
        notify.publish_boundaries(Boundaries { stopped: Some(true), ..Default::default() });
        assert!(input.admission(at, || Some(clock)).is_err());
    }

    #[test]
    fn input_retains_interval_reasons_across_resume_and_the_next_pause() {
        use crate::protocol::{AdmissionEpoch, QpcTick, SessionTimeUs};
        use crate::session::{AdmissionBoundary, PauseReason::{LowDisk, Sleep, User}};
        let pipeline = Arc::new(Pipeline::new(std::iter::empty()));
        let notify = pipeline.notifier();
        let wake = Arc::default();
        notify.connect_buffer(&wake);
        let mut input = notify.connect_buffer_boundaries().unwrap();
        let first = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(10) };
        let second = AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(30), time: SessionTimeUs(30) };
        notify.publish_input_boundary(Boundaries { pause_reasons: Some((first, Arc::from([User]))), ..Default::default() });
        assert_eq!(input.pause_interval_reasons(first), vec![User]);
        notify.publish_input_boundary(Boundaries { pause_reasons: Some((first, Arc::from([User, Sleep]))), ..Default::default() });
        let opened = AdmissionBoundary { qpc: QpcTick(20), time: SessionTimeUs(20), ..second };
        let stop = AdmissionBoundary { qpc: QpcTick(40), time: SessionTimeUs(40), ..second };
        notify.publish_input_boundary(Boundaries { reopened: Some((first, opened)),
            resumed_reasons: Some((first, Arc::from([User, Sleep]))), ..Default::default() });
        notify.publish_input_boundary(Boundaries { pause_reasons: Some((second, Arc::from([LowDisk]))), ..Default::default() });
        notify.publish_input_boundary(Boundaries { stopped: Some(false), stop_receipt: Some(stop), ..Default::default() });
        for (detected, pause) in [(9, None), (10, Some(10)), (19, Some(10)), (20, None),
            (29, None), (30, Some(30)), (39, Some(30)), (40, None), (41, None)] {
            assert_eq!(input.health_pause(SessionTimeUs(detected)), pause.map(SessionTimeUs));
        }
        assert_eq!(input.pause_interval_reasons(first), vec![User, Sleep]);
        assert_eq!(input.pause_interval_reasons(second), vec![LowDisk]);
    }

    #[test]
    fn stop_latch_can_precede_the_input_cutoff() {
        use super::super::controller::{Receipt, WorkerSession};
        use crate::protocol::{AdmissionEpoch, ClockOrigin, QpcFrequency, QpcTick, SessionTimeUs};
        use crate::session::AdmissionBoundary;
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let pipeline = Arc::new(Pipeline::new(std::iter::empty()));
        let mut input = pipeline.notifier().connect_buffer_boundaries().unwrap();
        worker.connect_fixture_pipeline(pipeline);
        let boundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(0) };
        let clock = ClockOrigin { origin_qpc: boundary.qpc, qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN) };
        let receipt = Receipt { clock, boundary, qpc: boundary.qpc, tick_anchor: None };
        worker.fixture_boundary(receipt, false);
        worker.request_stop();
        assert!(worker.closing());
        assert!(matches!(input.after_source_service(receipt, QpcTick(15)), Ok(std::ops::ControlFlow::Continue(_))));
        let cut = AdmissionBoundary { qpc: QpcTick(20), time: SessionTimeUs(10_000_000), ..boundary };
        worker.fixture_stop(Receipt { boundary: cut, qpc: cut.qpc, ..receipt });
        assert!(matches!(input.after_source_service(receipt, cut.qpc), Ok(std::ops::ControlFlow::Break(Some(c))) if c == cut));
    }

    #[test]
    fn input_subscription_after_stop_retains_pause_cutoff_and_distinct_stop_time() {
        use super::super::controller::{Admission, Receipt, WorkerSession};
        use crate::protocol::{AdmissionEpoch, ClockOrigin, QpcFrequency, QpcTick, SessionTimeUs};
        use crate::session::AdmissionBoundary;
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let notify = pipeline.notifier();
        worker.connect_fixture_pipeline(pipeline);
        let wake = Arc::default();
        let opening = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(0) };
        let clock = ClockOrigin { origin_qpc: opening.qpc, qpc_frequency: QpcFrequency(std::num::NonZeroU64::MIN.saturating_add(999_999)) };
        let receipt = Receipt { clock, boundary: opening, qpc: opening.qpc, tick_anchor: None };
        worker.fixture_boundary(receipt, false);
        let cut = AdmissionBoundary { qpc: QpcTick(20), time: SessionTimeUs(10), ..opening };
        let closing_anchor = crate::protocol::MessageTickAnchor { qpc: cut.qpc, tick64_ms: 20, qpc_bracket_ticks: 1 };
        worker.fixture_boundary(Receipt { boundary: cut, qpc: cut.qpc, tick_anchor: Some(closing_anchor), ..receipt }, true);
        let stop = AdmissionBoundary { qpc: QpcTick(30), time: SessionTimeUs(20), ..opening };
        let later_anchor = crate::protocol::MessageTickAnchor { qpc: stop.qpc, tick64_ms: 30, ..closing_anchor };
        worker.fixture_stop(Receipt { boundary: stop, qpc: stop.qpc, tick_anchor: Some(later_anchor), ..receipt });
        notify.connect_buffer(&wake);
        let mut input = notify.connect_buffer_boundaries().unwrap();
        assert!(notify.connect_buffer_boundaries().is_none());
        assert!(matches!(input.admission(QpcTick(40), || worker.attempt_origin()), Ok(Admission::Closed(Some(c))) if c == cut));
        assert_eq!(input.stop_receipt(), Some(stop));
        let mut stills = notify.connect_still_boundaries().unwrap();
        assert_eq!(stills.stop_receipt(), Some(stop));
        assert_eq!(stills.pending_pause(), None);
        assert_eq!(stills.epoch_cutoff(opening, "missing cutoff").ok(), Some(Some(cut)));
        assert!(notify.connect_still_boundaries().is_none());
        let mut video = notify.connect_video_prefix(MonitorId(1)).unwrap();
        let mut capture = notify.connect_capture_prefix(MonitorId(1)).unwrap();
        assert!(matches!(video.input_processed(cut), Ok(true)));
        assert!(matches!(capture.input_processed(cut), Ok(true)));
        assert!(notify.connect_video_prefix(MonitorId(1)).is_none());
        assert!(notify.connect_capture_prefix(MonitorId(1)).is_none());
        let start = video.wait_for_start(|| worker.attempt_origin()).ok().flatten().unwrap();
        assert_eq!((start.clock, start.boundary), (clock, opening));
        assert_eq!(video.stop_receipt(), Some(stop));
        let closed = input.closing_receipt(cut, Some(clock)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((closed.boundary, closed.tick_anchor), (opening, Some(closing_anchor)));
    }

    #[test]
    fn paused_video_wakes_on_control_even_with_no_packets() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1), MonitorId(2)].into_iter()));
        let notify = pipeline.notifier();
        let endpoints = [notify.video_wake(MonitorId(1)).unwrap(), notify.video_wake(MonitorId(2)).unwrap()];
        notify.publish(Event::Input);
        assert!(endpoints.iter().all(|wake| !wake.take()));
        notify.publish(Event::Control);
        for wake in endpoints { assert!(wake.take()); }
    }

    #[test]
    fn correction_notifications_retain_state_and_do_not_route_input_to_video() {
        let pipeline = Arc::new(Pipeline::new([MonitorId(1)].into_iter()));
        let png = Arc::new(Wake::default());
        let repair = Arc::new(Wake::default());
        let notify = pipeline.notifier();
        notify.publish(Event::Policy); // registration itself must prompt a state read
        notify.connect_png(&png);
        notify.connect_repair(&repair);
        assert!(png.take()); assert!(repair.take());
        notify.publish(Event::Control);
        assert!(png.take()); assert!(repair.take());
        for event in [Event::Policy, Event::Input] {
            notify.publish(event);
            assert!(png.take()); assert!(!repair.take());
        }
        let pending = pipeline.pending.bits();
        assert!(pipeline.slots.iter().all(|slot| slot.mailbox.lock().unwrap().bits == 0));
        notify.correction_changed();
        assert_eq!(pipeline.pending.bits(), pending, "correction-only wake must not enqueue capture work");
        assert!(pipeline.slots.iter().all(|slot| slot.mailbox.lock().unwrap().bits == 0));
        assert!(png.take()); assert!(repair.take());
        assert!(!png.take()); assert!(!repair.take());
    }

}
