//! The shared readback and PNG work of the held frames that public slots
//! selected, and the hand-off of each resolved slot's row.

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use crate::protocol::SessionTimeUs;

use super::super::{ProbeError, native::{HeldFrame, NativeFrame, NativeImages}, readback, still_png, still_rows, still_time::Missing};
use super::{
    NEXT_US, Stills,
    slot::{DropReason, Public, Role, Selected, SlotOutcome, State, Trigger},
};

#[cfg(feature = "dev-log")]
use super::diagnostics::Event as LogEvent;

const READBACK_WAIT: Duration = Duration::from_secs(3);

/// The readback and PNG job of one held frame, shared by every slot that
/// selected it (C2). Bytes are charged once per frame. The last attached slot
/// releases the work; a slot resolved while attached only detaches, and
/// dropping an unfinished PNG ticket cancels its job.
pub(in crate::platform::windows) struct FrameWork {
    category: Option<readback::Category>,
    retained_at: Instant,
    publishable: bool,
    selected: bool,
    consumer_at: SessionTimeUs,
    /// The PNG job takes the highest priority, the rate exemption and the
    /// least restrictive coverage among the slots attached before it starts.
    /// Each row is still checked against its own coverage.
    priority: still_png::Priority,
    exempt: bool,
    coverage: Option<still_rows::StillCoverage>,
    stage: WorkStage,
}

enum WorkStage {
    Native { frame: NativeFrame, _bytes: readback::Bytes },
    Ready(std::sync::Arc<readback::Pixels>),
    Readback(readback::Ticket),
    Encoding(still_png::Ticket),
    /// The slot outcome; `withdrawn` clears each slot's frame evidence.
    Done { outcome: SlotOutcome, withdrawn: bool },
}

impl FrameWork {
    pub(in crate::platform::windows) fn retained(frame: NativeFrame, bytes: readback::Bytes, priority: still_png::Priority) -> Self {
        Self { category: None, retained_at: Instant::now(), publishable: false, selected: false, consumer_at: frame.metadata.source_t_us, priority, exempt: false, coverage: None,
            stage: WorkStage::Native { frame, _bytes: bytes } }
    }

    pub(in crate::platform::windows) fn downloaded(pixels: std::sync::Arc<readback::Pixels>, priority: still_png::Priority) -> Self {
        Self { category: Some(pixels.category()), retained_at: Instant::now(), publishable: false, selected: false,
            consumer_at: pixels.metadata.source_t_us, priority, exempt: false, coverage: None, stage: WorkStage::Ready(pixels) }
    }

    pub(in crate::platform::windows) fn native_pending(&self) -> bool {
        matches!(self.stage, WorkStage::Native { .. })
    }

    pub(in crate::platform::windows) fn raise_priority(&mut self, priority: still_png::Priority) {
        if priority <= self.priority { return; }
        self.priority = priority;
        if let WorkStage::Encoding(ticket) = &self.stage {
            ticket.promote(self.priority, self.exempt, self.coverage.clone());
        }
    }

    /// Poll existing work. A ready buffer is submitted only when its slot supplies the PNG inbox.
    fn advance(&mut self, png: Option<(&still_png::Inbox, Option<&readback::Downloads>)>) {
        let done = |outcome: SlotOutcome, withdrawn: bool| WorkStage::Done { outcome, withdrawn };
        let png_dropped = |reason: still_png::Dropped| SlotOutcome::dropped(DropReason::Png(reason));
        self.stage = match &mut self.stage {
            WorkStage::Native { .. } => return,
            WorkStage::Readback(ticket) => {
                let Some(result) = ticket.try_result() else { return };
                match result {
                    Ok(pixels) if pixels.metadata.covered() => WorkStage::Ready(pixels),
                    Ok(_) => done(SlotOutcome::dropped(DropReason::ElevatedFrameUncertified), true),
                    Err(reason) => done(SlotOutcome::dropped(reason.into()), false),
                }
            }
            WorkStage::Ready(pixels) => {
                if !self.publishable { return; }
                let Some((png, downloads)) = png else { return };
                let pixels = std::sync::Arc::clone(pixels);
                match png.request_selected(pixels, self.priority, self.exempt, self.coverage.clone(), downloads) {
                    Ok(ticket) => WorkStage::Encoding(ticket),
                    Err(reason) => done(png_dropped(reason), false),
                }
            }
            WorkStage::Encoding(ticket) => match ticket.poll() {
                None => return,
                Some(still_png::Outcome::Saved { reference, reused, capture_revision }) => done(SlotOutcome::Saved {
                    image: reference.journal_file(), deduplicated: reused, capture_revision,
                }, false),
                Some(still_png::Outcome::Dropped(reason)) => done(png_dropped(reason),
                    matches!(reason, still_png::Dropped::ApprovalSuppressed)),
                Some(still_png::Outcome::Failed { operation, native_code }) => {
                    done(SlotOutcome::Failed { operation, native_code }, false)
                }
            },
            WorkStage::Done { .. } => return,
        };
    }

    fn owns_ram(&self) -> bool {
        matches!(self.stage, WorkStage::Readback(_) | WorkStage::Ready(_) | WorkStage::Encoding(_))
    }

    fn drop_payload(&mut self, reason: DropReason) {
        if let WorkStage::Native { frame, .. } = &self.stage {
            #[cfg(feature = "dev-log")]
            frame.note_release(format!("work_drop:{}", serde_json::to_string(&reason).unwrap_or_else(|_| "unknown".to_owned())));
            frame.release_native();
        }
        self.stage = WorkStage::Done { outcome: SlotOutcome::dropped(reason), withdrawn: false };
    }

    fn outcome(&self) -> Option<(SlotOutcome, bool)> {
        match &self.stage {
            WorkStage::Done { outcome, withdrawn } => Some((outcome.clone(), *withdrawn)),
            _ => None,
        }
    }
}

/// Attach a slot that retained the work's frame: its frame evidence is
/// recorded and its hold is released, because the readback copy is submitted.
fn attach(slot: &mut Public, work: &Rc<HeldFrame>) {
    let State::Selected(Selected::Retained(frame)) = &slot.state else { return };
    let frame = Rc::clone(frame);
    slot.record_frame(&frame.metadata);
    let mut shared = work.work.borrow_mut();
    // Publication permission is refreshed from every live slot before advancing.
    shared.priority = shared.priority.max(slot.priority());
    shared.exempt |= matches!(slot.role, Role::Before);
    if let Some(coverage) = slot.coverage.as_ref()
        && shared.coverage.as_ref().is_none_or(|old| coverage.last < old.last)
    {
        shared.coverage = Some(coverage.clone());
    }
    if let WorkStage::Encoding(ticket) = &shared.stage {
        ticket.promote(shared.priority, shared.exempt, shared.coverage.clone());
    }
    drop(shared);
    slot.state = State::Work(Rc::clone(work));
}

impl Stills {
    pub fn clear_watch(&mut self) {
        self.selected_since = None;
        if self.watch_state.take().is_some() && let Some(watch) = &self.watch { watch.send(None); }
    }

    pub fn has_selected_work(&self) -> bool {
        self.public.iter().any(|slot| matches!(&slot.state,
            State::Selected(Selected::Retained(_) | Selected::Buffer(..)) | State::Work(_)))
    }

    pub fn expire_native_epoch(&mut self) {
        for row in &mut self.public {
            let reading = matches!(&row.state, State::Work(work) if matches!(work.work.borrow().stage, WorkStage::Readback(_)));
            if reading || matches!(row.state, State::Selected(Selected::Retained(_) | Selected::Buffer(..))) {
                row.state = State::dropped(DropReason::NativeCaptureEpochClosed);
            }
        }
    }

    /// Resolve every open slot at the drain deadline. A PNG job that already
    /// finished keeps its result; dropping an unfinished ticket cancels the job
    /// before its write or publication.
    pub fn expire_drain(&mut self, stopping: bool) {
        let reason = DropReason::at_boundary(stopping, DropReason::StopDrainDeadline, DropReason::PauseDrainDeadline);
        for slot in &mut self.public {
            let finished = match &slot.state {
                State::Done(_) => continue,
                State::Work(work) => {
                    let mut work = work.work.borrow_mut();
                    work.advance(None);
                    work.outcome()
                }
                _ => None,
            };
            if finished.as_ref().is_some_and(|(_, withdrawn)| *withdrawn) {
                slot.withdraw_frame();
            }
            slot.state = State::Done(finished.map_or_else(|| SlotOutcome::dropped(reason), |(outcome, _)| outcome));
        }
    }

    pub fn work(
        &mut self, device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        images: &NativeImages, readbacks: &mut readback::Readbacks, png: &still_png::Inbox,
        now: SessionTimeUs, ticking: Instant,
    ) -> Result<(), ProbeError> {
        for slot in &mut self.public {
            if matches!(slot.state, State::Selected(Selected::Retained(_) | Selected::Buffer(..)) | State::Work(_))
                && let Some(reservation) = &mut slot.reservation {
                reservation.selected();
            }
        }
        self.public.retain_mut(|slot| {
            if let State::Selected(selection) = &mut slot.state {
                self.holds.resolve_buffer(selection, &images.history);
                if matches!(selection, Selected::SkipObservation) {
                    if let Some(ticket) = slot.reservation.take() { ticket.suppress(); }
                    return false;
                }
                if let Some((prefix, reason)) = slot.closed_selection {
                    let outside_prefix = match selection {
                        Selected::Retained(frame) => {
                            let meta = &frame.metadata;
                            meta.admission != prefix.epoch || meta.source_t_us >= prefix.time || meta.recv_t_us >= prefix.time
                        }
                        Selected::AwaitNext(_) | Selected::Waiting => true,
                        _ => false,
                    };
                    if outside_prefix { slot.state = State::dropped(reason); }
                }
            }
            true
        });
        self.select_waiting(images, now);
        self.attach_shared_work();
        self.refresh_confirmation(&images.cpu);
        for frame in self.holds.frames() {
            let native = frame.work.borrow().native_pending();
            if native { images.keep(frame); }
        }
        for frame in self.holds.frames() { frame.work.borrow_mut().advance(None); }
        self.submit_png(png, readbacks.downloads.as_ref().map(|(downloads, _)| downloads));
        self.advance_slots();
        self.start_readback(device, images, readbacks, ticking)?;
        self.finish_rows();
        self.sample_occupancy(images);
        if self.has_selected_work() { self.selected_since.get_or_insert(ticking); } else { self.selected_since = None; }
        let active = self.selected_since.map(|since| since.max(self.progress.borrow().0));
        if active != self.watch_state {
            if let Some(watch) = &self.watch { watch.send(active); }
            self.watch_state = active;
        }
        Ok(())
    }

    /// Select the next frame of each waiting public slot, up to `NEXT_US`
    /// after its trigger.
    fn select_waiting(&mut self, images: &NativeImages, now: SessionTimeUs) {
        for index in 0..self.public.len() {
            let slot = &self.public[index];
            let (Some(interval), State::Selected(selection @ (Selected::Waiting | Selected::AwaitNext(_)))) =
                (slot.interval, &slot.state) else { continue };
            let at = slot.at;
            // The deadline ends waiting for new captures. Service a history
            // advance already delivered, even when this poll was delayed.
            let expired = now.0.saturating_sub(at.0) >= NEXT_US;
            let selected = if selection.needs_next(&images.history) {
                match self.select_next(&images.history, interval, at) {
                    Selected::Waiting | Selected::AwaitNext(_) if expired => Selected::Missing(Missing::NoEligibleFrame),
                    selected => selected,
                }
            } else if expired {
                Selected::Missing(Missing::NoEligibleFrame)
            } else { continue };
            self.public[index].state = State::Selected(selected);
        }
    }

    /// Submit from the public event slots. A held frame can predate the event
    /// that selected it, and its pixels can become ready before an older source.
    fn submit_png(&self, png: &still_png::Inbox, downloads: Option<&readback::Downloads>) {
        loop {
            let mut deferred = false;
            let mut advanced = false;
            for slot in &self.public {
                let State::Work(frame) = &slot.state else { continue };
                {
                    let work = frame.work.borrow();
                    if !work.publishable || !matches!(work.stage, WorkStage::Ready(_)) { continue; }
                }
                if slot.operation.is_some() && self.public.iter().any(|other| {
                    if other.operation != slot.operation { return false; }
                    if matches!(other.state, State::Selected(Selected::Buffer(..))) { return true; }
                    let State::Work(earlier) = &other.state else { return false };
                    if earlier.metadata.source_t_us >= frame.metadata.source_t_us { return false; }
                    let work = earlier.work.borrow();
                    work.publishable && matches!(work.stage, WorkStage::Native { .. } | WorkStage::Readback(_) | WorkStage::Ready(_))
                }) { deferred = true; continue; }
                frame.work.borrow_mut().advance(Some((png, downloads)));
                advanced = true;
            }
            if !deferred || !advanced { break; }
        }
    }

    /// Resolve slots without a usable frame and collect finished work.
    fn advance_slots(&mut self) {
        for slot in &mut self.public {
            match &mut slot.state {
                State::Selected(Selected::Retained(frame)) if !frame.metadata.covered() => {
                    slot.state = State::dropped(DropReason::ElevatedFrameUncertified);
                }
                State::Selected(Selected::Capacity) => slot.state = State::dropped(DropReason::RetentionCapacity),
                State::Selected(Selected::Missing(Missing::NoEligibleFrame)) if matches!(slot.trigger, Trigger::Final) => {
                    slot.state = State::dropped(DropReason::NoEligibleFinalFrameInCaptureEpoch);
                }
                State::Selected(Selected::Missing(reason)) => {
                    slot.state = State::Done(SlotOutcome::Unavailable { reason: *reason });
                }
                State::Work(work) => {
                    let work = Rc::clone(work);
                    let work = work.work.borrow();
                    if let Some((outcome, withdrawn)) = work.outcome() {
                        if withdrawn { slot.withdraw_frame(); }
                        slot.state = State::Done(outcome);
                    }
                }
                _ => {}
            }
        }
    }

    /// A slot whose held frame already has shared work attaches to it.
    fn attach_shared_work(&mut self) {
        for slot in &mut self.public {
            if let State::Selected(Selected::Retained(frame)) = &slot.state {
                let frame = Rc::clone(frame);
                attach(slot, &frame);
            }
        }
    }

    /// Recompute permission from live authorized consumers. History/private
    /// references are never permission to publish, including after revocation.
    fn refresh_confirmation(&mut self, pool: &readback::CpuBuffers) {
        let mut classifications = Vec::new();
        for held in self.holds.frames() {
            let mut selected = false;
            let mut publishable = false;
            let mut priority = still_png::Priority::Idle;
            let mut consumer_at: Option<SessionTimeUs> = None;
            let mut rank = |p: still_png::Priority, at: SessionTimeUs| {
                priority = priority.max(p);
                consumer_at = Some(consumer_at.map_or(at, |old| old.max(at)));
            };
            for slot in &self.public {
                let same = match &slot.state {
                    State::Work(frame) | State::Selected(Selected::Retained(frame)) => Rc::ptr_eq(frame, &held),
                    _ => false,
                };
                if same && held.metadata.covered() && slot.coverage.as_ref().is_none_or(still_rows::StillCoverage::allows) {
                    selected = true;
                    publishable = true;
                    rank(slot.priority(), slot.at);
                }
            }
            for scroll in &self.scrolls {
                if scroll.protects(&held) { selected = true; rank(still_png::Priority::Next, scroll.end); }
            }
            if let Some(quiet) = self.quiet.candidate() && Rc::ptr_eq(&quiet.frame, &held) {
                rank(still_png::Priority::Settled, quiet.since);
            }
            let mut work = held.work.borrow_mut();
            if selected && !work.selected {
                self.counters.promoted = self.counters.promoted.saturating_add(1);
                #[cfg(feature = "dev-log")]
                self.diagnostics.note(LogEvent::Promote, None);
            }
            if let Some(category) = &work.category { classifications.push((category.clone(), selected)); }
            work.selected = selected;
            work.publishable = publishable;
            work.priority = priority;
            work.consumer_at = consumer_at.unwrap_or(held.metadata.source_t_us);
            if !publishable && let WorkStage::Encoding(ticket) = &work.stage {
                // The worker still owns the bytes until it acknowledges cancellation.
                ticket.cancel();
            }
        }
        pool.classify(&classifications);
    }

    pub fn sample_occupancy(&mut self, images: &NativeImages) {
        let (ram, selected, unconfirmed) = images.cpu.peaks();
        self.counters.ram_peak = self.counters.ram_peak.max(ram as u64);
        self.counters.selected_peak = self.counters.selected_peak.max(selected as u64);
        self.counters.unconfirmed_peak = self.counters.unconfirmed_peak.max(unconfirmed as u64);
    }

    /// Categories precede role priority. In-flight unconfirmed work blocks
    /// fallback to selected victims until its actual owner releases the bytes.
    fn reclaim_ram(&mut self, incoming: &Rc<HeldFrame>, used: usize) -> bool {
        let work = incoming.work.borrow();
        let selected = work.selected;
        let priority = work.priority;
        drop(work);
        let frames: Vec<_> = self.holds.frames().filter(|frame| !Rc::ptr_eq(frame, incoming)
            && frame.work.borrow().owns_ram()).collect();
        let has_unconfirmed = used > frames.len() || frames.iter().any(|frame| !frame.work.borrow().selected);
        let victim = frames.into_iter().filter(|frame| {
            let work = frame.work.borrow();
            let category = work.selected;
            (!category || selected && !has_unconfirmed)
                && (selected && !category || work.priority < priority)
        }).min_by_key(|frame| (frame.work.borrow().priority, std::cmp::Reverse(frame.work.borrow().consumer_at)));
        let Some(victim) = victim else { return false };
        let mut work = victim.work.borrow_mut();
        if !matches!(work.stage, WorkStage::Ready(_)) { return false; }
        if work.selected { self.counters.selected_evicted = self.counters.selected_evicted.saturating_add(1); }
        else { self.counters.unconfirmed_evicted = self.counters.unconfirmed_evicted.saturating_add(1); }
        #[cfg(feature = "dev-log")]
        self.diagnostics.note(if work.selected { LogEvent::EvictSelected } else { LogEvent::EvictUnconfirmed }, Some(used));
        work.drop_payload(DropReason::RetentionLowerPriority);
        true
    }

    pub fn retained_sources(&self, images: &NativeImages,
        sources: &mut Vec<(crate::protocol::AdmissionEpoch, crate::package::revocation::timeline::Bounds)>,
    ) {
        sources.extend(images.history.records.iter().filter(|frame| frame.native_pending())
            .filter_map(|frame| frame.metadata.retained_source()));
        sources.extend(self.holds.frames().filter_map(|held| held.metadata.retained_source()));
        images.cpu.retained_sources(sources);
    }

    /// Prepare a destination before dequeue/copy, rather than holding a fifth
    /// frame. Staging and real video Arc owners remain protected by the pool.
    pub fn prepare_capture(&mut self, device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        images: &mut NativeImages, readbacks: &mut readback::Readbacks, png: &still_png::Inbox, ticking: Instant,
    ) -> Result<bool, ProbeError> {
        if let Some(before) = self.retire_before { images.retire_before(before, &self.holds); }
        let free = images.free_destinations();
        // Start the oldest transfer as soon as staging and RAM are available.
        // A busy download does not prevent capture into another native slot.
        if free != 0 && (readbacks.has_pending() || !images.cpu.available()) {
            return Ok(true);
        }
        self.queue_oldest_readback(device, images, readbacks, png, ticking)?;
        let ready = free != 0 || images.free_destinations() != 0;
        #[cfg(feature = "dev-log")]
        if !ready { self.diagnostics.note(LogEvent::GpuWait, Some(images.cpu.used())); }
        Ok(ready)
    }

    pub fn queue_oldest_readback(&mut self, device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        images: &mut NativeImages, readbacks: &mut readback::Readbacks, _png: &still_png::Inbox, ticking: Instant,
    ) -> Result<(), ProbeError> {
        if let Some(frame) = images.oldest_native().cloned() {
            let held = self.holds.retain(&frame, still_png::Priority::Idle);
            if let Some(held) = held {
                images.keep(held);
                self.refresh_confirmation(&images.cpu);
                self.start_readback(device, images, readbacks, ticking)?;
            }
        }
        Ok(())
    }

    /// Transfer the oldest pending source. A source
    /// alias is released only after the ordered copy into the sole staging slot.
    fn start_readback(&mut self, device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        images: &NativeImages, readbacks: &mut readback::Readbacks, ticking: Instant,
    ) -> Result<(), ProbeError> {
        if readbacks.has_pending() {
            #[cfg(feature = "dev-log")]
            self.diagnostics.note(LogEvent::ReadbackWait, Some(images.cpu.used()));
            return Ok(());
        }
        let Some(held) = self.holds.frames().filter(|frame| frame.work.borrow().native_pending())
            .min_by_key(|frame| frame.metadata.source_t_us) else { return Ok(()) };
        if !images.cpu.available() && !self.reclaim_ram(&held, images.cpu.used()) {
            let mut work = held.work.borrow_mut();
            if work.selected { self.counters.selected_rejected = self.counters.selected_rejected.saturating_add(1); }
            else { self.counters.unconfirmed_rejected = self.counters.unconfirmed_rejected.saturating_add(1); }
            #[cfg(feature = "dev-log")]
            self.diagnostics.note(if work.selected { LogEvent::RejectSelected } else { LogEvent::RejectUnconfirmed }, Some(images.cpu.used()));
            work.drop_payload(DropReason::RetentionCapacity);
            return Ok(());
        }
        let mut work = held.work.borrow_mut();
        let WorkStage::Native { frame, .. } = &work.stage else { return Ok(()) };
        if !readbacks.fits(frame, images) { return Ok(()); }
        let meta = &frame.metadata;
        let request = readback::Request { frame: meta.id,
            geometry: meta.geometry.id, admission: meta.admission, deadline: ticking + READBACK_WAIT };
        match readbacks.try_retained(request, frame, device, images, work.selected)? {
            Some(Ok(ticket)) => {
                #[cfg(feature = "dev-log")]
                frame.note_release("readback_submitted".to_owned());
                frame.release_native();
                if ticket.category.is_some() {
                    work.category = ticket.category.clone();
                    self.counters.retention_to_readback_max_us = self.counters.retention_to_readback_max_us.max(
                        u64::try_from(work.retained_at.elapsed().as_micros()).unwrap_or(u64::MAX));
                    #[cfg(feature = "dev-log")]
                    self.diagnostics.note(LogEvent::ReadbackSubmit, Some(images.cpu.used()));
                    if !work.selected {
                        self.counters.spilled = self.counters.spilled.saturating_add(1);
                        #[cfg(feature = "dev-log")]
                        self.diagnostics.note(LogEvent::Spill, Some(images.cpu.used()));
                    }
                    self.progress.borrow_mut().0 = Instant::now();
                }
                work.stage = WorkStage::Readback(ticket);
            }
            Some(Err(reason)) => {
                work.drop_payload(reason.into());
            }
            None => {}
        }
        Ok(())
    }

    /// Hand each resolved slot's row to its reservation.
    fn finish_rows(&mut self) {
        let log = &mut self.drop_log;
        self.public.retain_mut(|slot| {
            let State::Done(outcome) = &slot.state else { return true };
            let row = slot.row(outcome, log);
            if let Some(ticket) = slot.reservation.take() {
                ticket.finish_frame(row, slot.coverage.take());
            }
            false
        });
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use super::super::super::readback::fixture_pixels;
    use super::super::slot::Trigger;

    #[test]
    fn private_ram_waits_for_public_permission_and_shares_one_png_job() {
        let pixels = fixture_pixels(1);
        let metadata = pixels.metadata.clone();
        let frame = Rc::new(HeldFrame { metadata: metadata.clone(), work: RefCell::new(FrameWork {
            category: None, retained_at: Instant::now(),
            publishable: false, selected: false, consumer_at: metadata.source_t_us, priority: still_png::Priority::Next, exempt: false, coverage: None,
            stage: WorkStage::Ready(pixels.into()),
        }) });
        let (png, _rows, _worker) = still_png::Worker::new(1);
        frame.work.borrow_mut().advance(Some((&png, None)));
        assert!(matches!(frame.work.borrow().stage, WorkStage::Ready(_)));
        let mut slot = Public::new(Trigger::Next, Role::Image, SessionTimeUs(51_000), metadata.geometry.id,
            metadata.admission, State::Selected(Selected::Retained(Rc::clone(&frame))));
        attach(&mut slot, &frame);
        frame.work.borrow_mut().publishable = true;
        frame.work.borrow_mut().advance(Some((&png, None)));
        assert!(matches!(frame.work.borrow().stage, WorkStage::Encoding(_)));
        let mut before = Public::new(Trigger::PreAction, Role::Before, SessionTimeUs(52_000), metadata.geometry.id,
            metadata.admission, State::Selected(Selected::Retained(Rc::clone(&frame))));
        attach(&mut before, &frame);
        assert!(frame.work.borrow().exempt);
        assert_eq!(frame.metadata.source_t_us, metadata.source_t_us);
        assert!(matches!(frame.work.borrow().stage, WorkStage::Encoding(_)));
    }
    fn ready_frame(pixels: readback::Pixels, selected: bool, priority: still_png::Priority) -> Rc<HeldFrame> {
        let metadata = pixels.metadata.clone();
        Rc::new(HeldFrame { metadata: metadata.clone(), work: RefCell::new(FrameWork {
            category: None, retained_at: Instant::now(),
            publishable: selected, selected, consumer_at: metadata.recv_t_us, priority,
            exempt: false, coverage: None, stage: WorkStage::Ready(pixels.into()),
        }) })
    }

    #[test]
    fn png_submission_orders_sources_within_each_event() {
        use crate::protocol::ObservationId;
        let (png, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), std::sync::Arc::new(readback::Budget::default()));
        let later = ready_frame(fixture_pixels(3), true, still_png::Priority::BeforeSeen);
        let earlier = ready_frame(fixture_pixels(2), true, still_png::Priority::BeforeSeen);
        let reused = ready_frame(fixture_pixels(1), true, still_png::Priority::Next);
        for (frame, seq, role) in [(&later, 1, Role::Before), (&earlier, 1, Role::Seen), (&reused, 2, Role::Image)] {
            let metadata = &frame.metadata;
            let mut slot = Public::new(Trigger::PreAction, role, metadata.recv_t_us, metadata.geometry.id,
                metadata.admission, State::Work(Rc::clone(frame)));
            slot.operation = Some(ObservationId(seq));
            stills.public.push_back(slot);
        }
        stills.submit_png(&png, None);
        assert!(matches!(earlier.work.borrow().stage, WorkStage::Encoding(_)));
        assert!(matches!(reused.work.borrow().stage, WorkStage::Encoding(_)));
        assert!(matches!(later.work.borrow().stage, WorkStage::Encoding(_)));
    }

    fn empty_incoming(selected: bool, priority: still_png::Priority) -> Rc<HeldFrame> {
        let frame = ready_frame(fixture_pixels(100), selected, priority);
        frame.work.borrow_mut().drop_payload(DropReason::RetentionCapacity);
        frame
    }

    /// Calls production reclaim on twenty real buffers from ONE CpuBuffers.
    #[test]
    fn ram_admission_obeys_category_before_role_and_releases_real_capacity() {
        use still_png::Priority::{Idle, Next, BeforeSeen};
        for (incoming_selected, existing_selected, incoming_priority, victim_priority, evicts) in [
            (false, true, BeforeSeen, Idle, false),
            (true, false, Idle, BeforeSeen, true),
            (false, false, Next, Idle, true),
            (false, false, Next, Next, false),
            (true, true, Next, Idle, true),
            (true, true, Next, Next, false),
        ] {
            let budget = std::sync::Arc::new(readback::Budget::default());
            let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
            let (_, mut rows, _) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), budget.clone());
            let frames: Vec<_> = (0..20).map(|id| {
                let frame = ready_frame(readback::fixture_pixels_in(id, &pool, &budget), existing_selected, victim_priority);
                stills.holds.register_fixture(&frame);
                frame
            }).collect();
            assert_eq!(pool.used(), 20);
            let incoming = empty_incoming(incoming_selected, incoming_priority);
            assert_eq!(stills.reclaim_ram(&incoming, pool.used()), evicts);
            assert_eq!(pool.used(), if evicts { 19 } else { 20 });
            if evicts { assert!(frames[19].work.borrow().outcome().is_some()); }
        }
    }

    #[test]
    fn mixed_pool_loses_unconfirmed_first_and_uses_consumer_time_for_ties() {
        use still_png::Priority::{Idle, BeforeSeen};
        let budget = std::sync::Arc::new(readback::Budget::default());
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let (_, mut rows, _) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), budget.clone());
        let frames: Vec<_> = (0..20).map(|id| {
            let frame = ready_frame(readback::fixture_pixels_in(id, &pool, &budget), id < 18,
                if id < 18 { Idle } else { BeforeSeen });
            stills.holds.register_fixture(&frame);
            frame
        }).collect();
        frames[18].work.borrow_mut().consumer_at = SessionTimeUs(2_000_000);
        let incoming = empty_incoming(true, Idle);
        assert!(stills.reclaim_ram(&incoming, pool.used()));
        assert!(frames[18].work.borrow().outcome().is_some());
        assert!(frames[19].work.borrow().outcome().is_none());
        assert!(frames[..18].iter().all(|f| f.work.borrow().outcome().is_none()));
    }

    #[test]
    fn shared_authorization_is_live_and_inflight_unconfirmed_blocks_selected_eviction() {
        use still_png::Priority::{Idle, BeforeSeen};
        let budget = std::sync::Arc::new(readback::Budget::default());
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let (png, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), budget.clone());
        let frames: Vec<_> = (0..20).map(|id| {
            let frame = ready_frame(readback::fixture_pixels_in(id, &pool, &budget), true, Idle);
            stills.holds.register_fixture(&frame);
            stills.public.push_back(Public::new(Trigger::Observe, Role::Image, SessionTimeUs(2_000_000),
                frame.metadata.geometry.id, frame.metadata.admission, State::Work(frame.clone())));
            frame
        }).collect();
        // A private alias cannot demote a frame that still has an authorized slot.
        let private_alias = frames[19].clone();
        stills.refresh_confirmation(&pool);
        assert!(private_alias.work.borrow().selected);
        assert_eq!(pool.used(), 20);
        frames[19].work.borrow_mut().advance(Some((&png, None)));
        assert!(matches!(frames[19].work.borrow().stage, WorkStage::Encoding(_)));
        stills.public.pop_back();
        stills.refresh_confirmation(&pool);
        assert!(!private_alias.work.borrow().selected);
        // Cancellation is requested but the actual PNG owner still holds bytes.
        assert_eq!(pool.used(), 20);
        assert!(!stills.reclaim_ram(&empty_incoming(true, BeforeSeen), pool.used()));
        assert!(frames[..19].iter().all(|f| f.work.borrow().outcome().is_none()));
    }

    #[test]
    fn closing_input_preserves_completed_scroll_and_excludes_a_burst_ending_at_cutoff() {
        use super::super::{FrameHistory, scroll::Scroll};
        use crate::{protocol::QpcTick, session::AdmissionBoundary};
        let history = FrameHistory {
            records: Default::default(), last_evicted: None, change_revision: 0,
            #[cfg(feature = "dev-log")] metadata_compactions: 0,
        };
        for stopping in [false, true] {
            let (_, mut rows, _worker) = still_png::Worker::new(1);
            let (_, mut stills) = Stills::new(rows.remove(0), Default::default());
            let frame = ready_frame(fixture_pixels(1), false, still_png::Priority::Next);
            let cutoff = AdmissionBoundary { epoch: frame.metadata.admission, qpc: QpcTick(60_000),
                time: SessionTimeUs(60_000) };
            stills.receipt = cutoff.time;
            stills.scrolls.push(Scroll::fixture(frame.clone()));
            stills.close_selection(cutoff, DropReason::AdmissionClosedBeforeSelection);
            assert!(stills.public.is_empty());
            assert_eq!(stills.scrolls.len(), 1);
            stills.finish_scroll_prefix(&history, cutoff.time, stopping);
            stills.close_selection(cutoff, DropReason::AdmissionClosedBeforeSelection);
            assert!(matches!(&stills.public[0].state,
                State::Selected(Selected::Retained(next)) if Rc::ptr_eq(next, &frame)));
            assert_eq!(stills.public[0].closed_selection.map(|(prefix, _)| prefix.time), Some(cutoff.time));
            assert!(matches!(stills.public[1].state, State::Done(SlotOutcome::Dropped { .. })));

            let mut active = Scroll::fixture(frame.clone());
            active.end = cutoff.time;
            stills.scrolls.push(active);
            stills.finish_scroll_prefix(&history, cutoff.time, stopping);
            assert!(stills.scrolls.is_empty());
            assert_eq!(stills.public.len(), 4);
            for slot in stills.public.iter().skip(2) {
                assert!(matches!((&slot.state, stopping),
                    (State::Done(SlotOutcome::Dropped { reason: DropReason::StopBeforeScrollEnd }), true)
                    | (State::Done(SlotOutcome::Dropped { reason: DropReason::PauseBeforeScrollEnd }), false)));
            }
        }
    }

    #[test]
    fn approved_scroll_protects_pixels_before_end_certification_without_publishing() {
        let budget = std::sync::Arc::new(readback::Budget::default());
        let (png, mut rows, _worker) = still_png::Worker::new(1);
        let (_, mut stills) = Stills::new(rows.remove(0), budget.clone());
        let pool = readback::CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let frame = ready_frame(readback::fixture_pixels_in(1, &pool, &budget), false, still_png::Priority::Next);
        stills.holds.register_fixture(&frame);
        stills.scrolls.push(super::super::scroll::Scroll::fixture(frame.clone()));
        stills.refresh_confirmation(&pool);
        assert!(frame.work.borrow().selected);
        assert!(!frame.work.borrow().publishable);
        frame.work.borrow_mut().advance(Some((&png, None)));
        assert!(matches!(frame.work.borrow().stage, WorkStage::Ready(_)));
        assert!(!stills.reclaim_ram(&empty_incoming(false, still_png::Priority::BeforeSeen), 1));
        stills.scrolls.clear();
        stills.refresh_confirmation(&pool);
        assert!(!frame.work.borrow().selected);
        assert!(stills.reclaim_ram(&empty_incoming(false, still_png::Priority::Next), 1));
    }

    /// Run explicitly on Windows. Known raw frames exercise the actual native
    /// leases, D3D readback, shared private work and one preallocated RAM pool.
    /// This does not substitute for WGC/trigger or video-mode acceptance.
    #[test]
    #[ignore = "requires Windows D3D hardware and about 650 MB of raw resources"]
    fn twenty_native_frames_reach_private_ram_in_one_second() {
        use std::{sync::Arc, thread};
        use windows::Win32::{Foundation::HMODULE, Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, ID3D11Device},
            Dxgi::{IDXGIAdapter, Common::DXGI_FORMAT_B8G8R8A8_UNORM},
        }};
        use super::super::super::{com_apartment, pixels, readback::{self, BURST_IMAGES, GPU_IMAGES}};
        use crate::capture::frame::FrameExtent;
        let _apartment = com_apartment().unwrap_or_else(|error| panic!("{error}"));
        let mut device: Option<ID3D11Device> = None;
        unsafe {
            D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None).unwrap();
        }
        let device = device.unwrap();
        let extent = FrameExtent::new(3000, 2000).unwrap();
        let budget = Arc::new(readback::Budget::default());
        let mut images = NativeImages::new(&device, extent, &budget).unwrap_or_else(|error| panic!("{error}"));
        let source = pixels::texture(&device, 3000, 2000, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(images.allocation_bytes(), 4 * readback::image_bytes(extent).unwrap() as u64);
        let mut readbacks = readback::Readbacks::new(Arc::clone(&budget));
        let (png, mut rows, _png_worker) = still_png::Worker::new(1);
        let (_requests, mut observations) = Stills::new(rows.remove(0), budget);
        let mut retained = Vec::new();
        let mut expected = Vec::new();
        let mut payload = vec![0_u8; readback::image_bytes(extent).unwrap()];
        let start = Instant::now();
        for index in 0..BURST_IMAGES {
            let scheduled = start + Duration::from_millis(index as u64 * 50);
            while Instant::now() < scheduled {
                readbacks.poll(&images, Instant::now()).unwrap_or_else(|error| panic!("{error}"));
                observations.work(&device, &images, &mut readbacks, &png,
                    SessionTimeUs(index as i64 * 50_000), Instant::now()).unwrap_or_else(|error| panic!("{error}"));
                thread::sleep(Duration::from_millis(1));
            }
            for pixel in payload.chunks_exact_mut(4) { pixel.copy_from_slice(&[index as u8, 17, 93, 255]); }
            unsafe { images.context().UpdateSubresource(&source, 0, None, payload.as_ptr().cast(), 3000 * 4, 0); }
            let texture = images.copy(&source, None).unwrap_or_else(|error| panic!("{error}")).expect("native transfer queue pressure");
            let mut metadata = fixture_pixels(index as u64).metadata;
            metadata.extent = extent;
            metadata.geometry.bounds = crate::protocol::PhysicalRect::new(0, 0, 3000, 2000).unwrap();
            let id = metadata.id;
            expected.push((id, metadata.source_t_us, blake3::hash(&payload)));
            images.remember(texture, metadata);
            let selected = observations.retain(Ok(images.history.records.back().unwrap()), still_png::Priority::Next);
            let Selected::Retained(frame) = selected else { panic!("a generated frame was not retained"); };
            retained.push(frame);
            observations.work(&device, &images, &mut readbacks, &png,
                SessionTimeUs(index as i64 * 50_000), Instant::now()).unwrap_or_else(|error| panic!("{error}"));
            assert!(observations.holds.frames().filter(|held| held.work.borrow().native_pending()).count() <= GPU_IMAGES);
        }
        assert!(start.elapsed() <= Duration::from_secs(1),
            "fixture generation itself exceeded one second; the throughput run is inconclusive");
        let limit = start + Duration::from_secs(5);
        while retained.iter().any(|frame| !matches!(frame.work.borrow().stage, WorkStage::Ready(_))) {
            assert!(Instant::now() < limit, "readback failed to drain");
            readbacks.poll(&images, Instant::now()).unwrap_or_else(|error| panic!("{error}"));
            observations.work(&device, &images, &mut readbacks, &png, SessionTimeUs(1_000_000), Instant::now()).unwrap_or_else(|error| panic!("{error}"));
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(retained.len(), BURST_IMAGES);
        assert!(!images.cpu.available());
        for (frame, (id, source_time, digest)) in retained.iter().zip(expected) {
            assert_eq!(frame.metadata.id, id);
            assert_eq!(frame.metadata.source_t_us, source_time);
            let work = frame.work.borrow();
            assert!(!work.publishable);
            let WorkStage::Ready(pixels) = &work.stage else { panic!("private pixels were published or lost"); };
            assert_eq!(blake3::hash(pixels.bgra()), digest);
        }
        // The original selectors cross from recent GPU history into spilled
        // RAM with the exact IDs and original source times, without a new copy.
        let meta = &retained[6].metadata;
        let interval = super::super::super::still_time::Interval { geometry: meta.geometry.id,
            capture: meta.id.epoch, admission: meta.admission, elevated_visit: None };
        let adjustment = super::super::super::still_time::Adjustment::from_receipt(SessionTimeUs(300_001), None).unwrap();
        let pair = super::super::super::still_time::preceding(&images.history, interval, adjustment, (60, 1));
        let Selected::Retained(before) = observations.retain(pair.before, still_png::Priority::BeforeSeen) else { panic!("lost spilled before"); };
        let Selected::Retained(seen) = observations.retain(pair.seen, still_png::Priority::BeforeSeen) else { panic!("lost spilled seen"); };
        assert!(Rc::ptr_eq(&before, &retained[6]));
        assert!(Rc::ptr_eq(&seen, &retained[5]));
        assert_eq!(images.cpu.used(), 20);
        before.work.borrow_mut().drop_payload(DropReason::RetentionLowerPriority);
        let pair = super::super::super::still_time::preceding(&images.history, interval, adjustment, (60, 1));
        assert_eq!(pair.before.unwrap().metadata.id, retained[6].metadata.id);
        let Selected::Retained(lost) = observations.retain(pair.before, still_png::Priority::BeforeSeen) else { panic!("lost tombstone"); };
        assert!(lost.work.borrow().outcome().is_some());
        drop((before, seen, lost));
        drop(retained);
        images.clear_history();
        assert!(images.cpu.available());
        // Even the first native source starts transferring without an input event.
        for index in 100..108_u64 {
            if index == 101 {
                assert_eq!(images.free_destinations(), GPU_IMAGES - 1);
            }
            let limit = Instant::now() + Duration::from_secs(3);
            while !observations.prepare_capture(&device, &mut images, &mut readbacks, &png, Instant::now())
                .unwrap_or_else(|e| panic!("{e}"))
            {
                assert!(Instant::now() < limit, "spill could not free a native destination");
                readbacks.poll(&images, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
                observations.work(&device, &images, &mut readbacks, &png, SessionTimeUs(6_000_000), Instant::now())
                    .unwrap_or_else(|e| panic!("{e}"));
                thread::sleep(Duration::from_millis(1));
            }
            if index == 101 {
                assert!(readbacks.has_pending());
                assert!(!images.history.records.front().unwrap().native_pending());
                assert!(images.free_destinations() > 0);
            }
            for pixel in payload.chunks_exact_mut(4) { pixel.copy_from_slice(&[index as u8, 17, 93, 255]); }
            unsafe { images.context().UpdateSubresource(&source, 0, None, payload.as_ptr().cast(), 3000 * 4, 0); }
            let texture = images.copy(&source, None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let mut metadata = fixture_pixels(index).metadata;
            metadata.extent = extent;
            metadata.geometry.bounds = crate::protocol::PhysicalRect::new(0, 0, 3000, 2000).unwrap();
            images.remember(texture, metadata);
        }
        let frame = images.history.records.iter().find(|f| f.metadata.id.sequence.0 == 101).unwrap();
        assert!(!frame.native_pending());
        let Selected::Retained(late) = observations.retain(Ok(frame), still_png::Priority::BeforeSeen) else { panic!("spill lost late event"); };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(late.work.borrow().stage, WorkStage::Ready(_)) {
            assert!(Instant::now() < deadline);
            readbacks.poll(&images, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            observations.work(&device, &images, &mut readbacks, &png, SessionTimeUs(6_000_000), Instant::now())
                .unwrap_or_else(|e| panic!("{e}"));
        }
        {
            let work = late.work.borrow();
            let WorkStage::Ready(pixels) = &work.stage else { unreachable!() };
            assert!(pixels.bgra().chunks_exact(4).all(|p| p == [101, 17, 93, 255]));
            assert_eq!(pixels.metadata.source_t_us, SessionTimeUs(5_050_000));
        }
        drop(late);
        let deadline = Instant::now() + Duration::from_secs(3);
        while readbacks.has_pending() {
            assert!(Instant::now() < deadline);
            readbacks.poll(&images, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            thread::sleep(Duration::from_millis(1));
        }
        images.clear_history();
        // Real external Arc consumers (video timeline waiting) prevent reuse
        // even after every still alias relinquishes the same source.
        let mut video_aliases = Vec::new();
        for index in 200..204 {
            let texture = images.copy(&source, None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            video_aliases.push(Arc::clone(&texture));
            images.remember(texture, fixture_pixels(index).metadata);
            images.history.records.back().unwrap().release_native();
        }
        assert_eq!(images.free_destinations(), 0);
        assert!(images.copy(&source, None).unwrap_or_else(|e| panic!("{e}")).is_none());
        video_aliases.pop();
        assert!(images.free_destinations() > 0);
    }

}

#[cfg(test)]
#[path = "burst_acceptance.rs"]
mod burst_acceptance;
