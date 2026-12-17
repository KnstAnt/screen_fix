use std::{
    sync::{
        Arc, Weak,
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    time::Instant,
};

use windows::Win32::Graphics::{
    Direct3D11::ID3D11Device,
};

use crate::{
    capture::frame::{FrameExtent, FrameMetadata},
};

use super::{ProbeError, native::NativeImages, pixels};

/// Twenty retained images plus two destinations in the same stock.
pub(super) const BURST_IMAGES: usize = 20;
pub(super) const CPU_IMAGES: usize = BURST_IMAGES + 2;
pub(super) const GPU_IMAGES: usize = 4;
const BYTE_IMAGES: usize = GPU_IMAGES + CPU_IMAGES + 1;

/// The raw burst buffers are allocated before capture admission.
/// Old-epoch pixels retain only their own allocation, not an idle old pool.
pub(super) struct CpuBuffers {
    stock: Arc<Stock>,
}

type Stock = concurrent_queue::ConcurrentQueue<Vec<u8>>;

impl CpuBuffers {
    #[cfg(test)]
    pub fn fixture_released(&self) -> Box<dyn Fn() -> bool> {
        let weak = Arc::downgrade(&self.stock); Box::new(move || weak.upgrade().is_none())
    }

    pub fn new(bytes: usize) -> Result<Self, ProbeError> {
        let stock = Arc::new(Stock::bounded(CPU_IMAGES));
        for _ in 0..CPU_IMAGES {
            let mut buffer = Vec::new();
            buffer.try_reserve_exact(bytes).map_err(|_| super::unavailable("Reserve the still burst CPU buffers"))?;
            buffer.resize(bytes, 0);
            stock.push(buffer).expect("one allocation per pool slot");
        }
        Ok(Self { stock })
    }

    fn checkout(&self) -> Result<CpuBuffer, Rejected> {
        let bytes = self.stock.pop().map_err(|_| Rejected::Pressure)?;
        Ok(CpuBuffer { stock: Arc::downgrade(&self.stock), bytes })
    }

    #[cfg(test)]
    pub fn used(&self) -> usize { CPU_IMAGES - self.stock.len() }
}

struct CpuBuffer {
    stock: Weak<Stock>,
    bytes: Vec<u8>,
}

impl Drop for CpuBuffer {
    fn drop(&mut self) {
        if !self.bytes.is_empty() && let Some(stock) = self.stock.upgrade() {
            // Every checked-out allocation owns one vacancy in this bounded queue.
            let returned = stock.push(std::mem::take(&mut self.bytes));
            debug_assert!(returned.is_ok());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rejected {
    Pressure,
    EpochMismatch,
    ApprovalSuppressed,
    Expired,
    Closed,
    CaptureFailed,
}

#[cfg(feature = "dev-log")]
fn log_rejection(logs: &mut [crate::devlog::RunLog; 6], stage: &'static str, reason: Rejected) {
    let index = match reason {
        Rejected::Pressure => 0, Rejected::EpochMismatch => 1, Rejected::ApprovalSuppressed => 2,
        Rejected::Expired => 3, Rejected::Closed => 4, Rejected::CaptureFailed => 5,
    };
    logs[index].note(|| format!("stage={stage} reason={reason:?}"));
}

pub(super) struct Pixels {
    pub metadata: FrameMetadata,
    bytes: CpuBuffer,
}

impl Pixels {
    pub fn bgra(&self) -> &[u8] {
        &self.bytes.bytes
    }
}

#[derive(Default)]
pub(super) struct Budget {
    #[cfg(any(test, feature = "dev-log"))]
    completed: std::cell::Cell<u64>,
    #[cfg(any(test, feature = "dev-log"))]
    delay_max_us: std::cell::Cell<u64>,
    #[cfg(any(test, feature = "dev-log"))]
    map_copy_max_us: std::cell::Cell<u64>,
}

impl Budget {
    pub fn prepare(&self, extent: FrameExtent) -> Result<(), ProbeError> {
        image_bytes(extent).and_then(|bytes| bytes.checked_mul(BYTE_IMAGES))
            .ok_or_else(|| super::unavailable("The still burst byte budget overflows"))?;
        Ok(())
    }

    #[cfg(any(test, feature = "dev-log"))]
    pub fn statistics(&self) -> (u64, u64, u64) {
        (self.completed.get(), self.delay_max_us.get(), self.map_copy_max_us.get())
    }

}

pub(super) fn image_bytes(extent: FrameExtent) -> Option<usize> {
    (extent.width.get() as usize).checked_mul(4)?.checked_mul(extent.height.get() as usize)
}

/// The caller holds the map for the duration of this copy.
unsafe fn copy_rows(rows: pixels::Rows, buffer: &mut CpuBuffer) {
    #[cfg(feature = "dev-log")]
    let _cpu = super::gpu_diagnostics::Cpu::new("still_rows");
    let mut offset = 0;
    unsafe { rows.for_each(|row| {
        buffer.bytes[offset..offset + row.len()].copy_from_slice(row);
        offset += row.len();
    }); }
}

/// Outside the timed feed, repeat the same copy on the last completed staging image.
/// Alternate order and swap pool buffers to reduce cache and destination bias.
#[cfg(all(test, feature = "dev-log"))]
pub(super) fn fixture_copy_comparison(images: &NativeImages, extent: FrameExtent)
    -> Result<(usize, [Vec<u128>; 2]), ProbeError>
{
    let width = extent.width.get() as usize * 4;
    let height = extent.height.get() as usize;
    let mut buffers = [images.cpu.checkout().unwrap(), images.cpu.checkout().unwrap()];
    let mut samples = [Vec::new(), Vec::new()];
    let mut pitch = 0;
    for round in 0..32 {
        for step in 0..2 {
            let mode = (round + step) % 2;
            if mode == 1 && pitch != width { continue; }
            let (guard, rows) = pixels::map_rows(images.context(), &images.still_staging, width, height,
                ["still_map", "still_rows", "still_unmap"])?
                .ok_or_else(|| super::unavailable("Fixture staging texture still busy after drain"))?;
            let stride = rows.fixture_pitch();
            if pitch != 0 { assert_eq!(pitch, stride); }
            pitch = stride;
            let began = Instant::now();
            let rows = if mode == 1 { rows.into_copy_chunks() } else { rows };
            // The mapping stays live through the synchronous production copy.
            unsafe { copy_rows(rows, &mut buffers[mode]); }
            let elapsed = began.elapsed().as_micros();
            std::hint::black_box(&buffers[mode].bytes);
            drop(guard);
            samples[mode].push(elapsed);
        }
        if pitch == width {
            assert!(buffers[0].bytes == buffers[1].bytes, "packed and row copies differ");
        }
        if round % 2 == 1 { buffers.swap(0, 1); }
    }
    Ok((pitch, samples))
}

use super::encode::nv12::{Locked, Target, Written};

pub(super) enum Copied {
    Native(Written),
    #[cfg(all(test, feature = "dev-log"))]
    Comparison(pixels::PackedVideo),
}

enum Destination {
    Native(Target),
    #[cfg(all(test, feature = "dev-log"))]
    Comparison(pixels::Packing),
}

pub(super) struct VideoJob {
    #[cfg(feature = "dev-log")] queued: Instant,
    rows: pixels::Rows,
    destination: Destination,
    result: SyncSender<Result<Copied, Rejected>>,
    // Close the reply before signalling cancellation to capture.
    _wake: VideoWake,
}
impl VideoJob {
    pub(super) fn copy(self) {
        #[cfg(feature = "dev-log")]
        super::gpu_diagnostics::record_wait("video_download_queue", self.queued.elapsed());
        // PendingCopy owns both the map and the lock until this reply or
        // sender destruction. No pointer remains in use when try_send runs.
        let copied = match self.destination {
            Destination::Native(target) => Copied::Native(unsafe { target.copy(self.rows) }),
            #[cfg(all(test, feature = "dev-log"))]
            Destination::Comparison(mode) => Copied::Comparison(unsafe { self.rows.pack_video(None, mode) }),
        };
        let _ = self.result.try_send(Ok(copied));
    }
}

struct VideoWake(super::pipeline::Notify);
impl Drop for VideoWake {
    fn drop(&mut self) {
        self.0.publish(super::pipeline::Event::Gpu);
    }
}

pub(super) fn download_video(downloads: &Downloads, notify: &super::pipeline::Notify,
    mapped: pixels::Mapped, rows: pixels::Rows,
    #[cfg(all(test, feature = "dev-log"))] mode: Option<pixels::Packing>,
) -> Result<PendingCopy, ProbeError> {
    let native = || -> Result<_, ProbeError> {
        let (lock, target) = Locked::allocate(&rows)?;
        Ok((Some(lock), Destination::Native(target)))
    };
    #[cfg(all(test, feature = "dev-log"))]
    let (lock, destination) = match mode {
        Some(mode) => (None, Destination::Comparison(mode)),
        None => native()?,
    };
    #[cfg(not(all(test, feature = "dev-log")))]
    let (lock, destination) = native()?;
    let (reply, result) = sync_channel(1);
    let pending = PendingCopy { lock, downloads: downloads.clone(), result: Some(result), _mapped: mapped,
        #[cfg(feature = "dev-log")] started: Instant::now() };
    let job = VideoJob {
        #[cfg(feature = "dev-log")] queued: Instant::now(),
        rows, destination, result: reply, _wake: VideoWake(notify.clone()) };
    if matches!(downloads.send_counted(job, |_| ()), super::pipeline::channel::Delivery::Closed) {
        return Err(super::unavailable("The CPU download queue is closed"));
    }
    Ok(pending)
}

#[cfg(test)]
pub(super) fn check_closed_download(mapped: pixels::Mapped, rows: pixels::Rows) {
    let notify = Arc::new(super::pipeline::Pipeline::new([crate::protocol::MonitorId(1)].into_iter())).notifier();
    let capture = notify.capture_wake().unwrap();
    let (send, receive) = download_queue(1).unwrap_or_else(|e| panic!("{e}"));
    let mut pending = download_video(&send, &notify, mapped, rows, #[cfg(feature = "dev-log")] None)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(pending.poll(), Ok(None)));
    assert!(!capture.take());
    drop(receive);
    assert!(capture.take());
    assert!(pending.poll().is_err());
    assert!(pending.result.is_none());
    drop(pending);
    assert!(!capture.take());
}

#[cfg(test)]
pub(super) fn check_cancelled_copy(mapped: pixels::Mapped, rows: pixels::Rows, capacity: usize) {
    let (send, mut receive) = download_queue(1).unwrap_or_else(|e| panic!("{e}"));
    let mut pending = download_video(&send, &Default::default(), mapped, rows, #[cfg(feature = "dev-log")] None)
        .unwrap_or_else(|e| panic!("{e}"));
    let Ok(mut job) = receive.try_recv() else { panic!("missing CPU job"); };
    assert!(pending.poll().unwrap_or_else(|e| panic!("{e}")).is_none());
    // Timestamp the actual response before forwarding it in this fixture.
    // The D3D map stays on the capture thread throughout cancellation.
    let (observed, reply) = sync_channel(1);
    let result = std::mem::replace(&mut job.result, observed);
    let start = Instant::now();
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            job.copy();
            let copied = reply.recv().unwrap();
            assert!(matches!(&copied, Ok(Copied::Native(n)) if n.bytes == capacity));
            let finished = Instant::now();
            assert!(result.try_send(copied).is_ok());
            finished
        });
        drop(pending);
        let unmapped = Instant::now();
        let finished = reader.join().unwrap();
        assert!(finished <= unmapped);
        println!("PERF_LAST phase=cpu_cancelled_copy reader_done_us={} unmapped_us={}",
            finished.duration_since(start).as_micros(), unmapped.duration_since(start).as_micros());
    });
}

pub(super) type Downloads = super::pipeline::channel::Sender<VideoJob>;
#[cfg(test)]
pub(super) fn download_queue(monitors: usize) -> Result<(Downloads, super::pipeline::channel::Receiver<VideoJob>), ProbeError> {
    download_queue_with_wake(monitors, Default::default())
}
fn download_queue_with_wake(monitors: usize, wake: Arc<super::pipeline::Wake>)
    -> Result<(Downloads, super::pipeline::channel::Receiver<VideoJob>), ProbeError> {
    // The converter and format probe each have at most one NV12 download.
    let capacity = monitors.checked_mul(2)
        .filter(|&n| n != 0).ok_or_else(|| super::unavailable("Invalid monitor count for CPU download"))?;
    let pair = super::pipeline::channel::channel_with_capacity(wake, capacity);
    #[cfg(feature = "dev-log")]
    pair.0.classify(&["Video"], |_| 0);
    Ok(pair)
}

pub(super) struct BufferInputs {
    pub downloads: Downloads,
    pub selection: super::readback_selection::Input,
    pub wake: Arc<super::pipeline::Wake>,
    pub png_writes: super::pipeline::channel::Sender<Instant>,
}

type BufferInput = Box<dyn FnOnce(std::rc::Rc<super::context::FramePolicy>) -> screen_fix_native_observation::events::BufferStep + Send>;

pub(super) fn buffer_service(worker: super::controller::WorkerSession, monitors: usize, notify: super::pipeline::Notify, event: Arc<screen_fix_native_observation::wake::WakeEvent>)
    -> Result<(BufferInputs, super::pipeline::channel::Sender<super::input::Session>, BufferInput), ProbeError> {
    let wake = Arc::new(super::pipeline::Wake::for_messages(event));
    notify.connect_buffer(&wake);
    let (downloads, mut jobs) = download_queue_with_wake(monitors, wake.clone())?;
    let (selection, mut incoming) = super::readback_selection::inputs(wake.clone());
    #[cfg(feature = "dev-log")]
    let mut reported_close = false;
    let (png_writes, mut writes) = super::pipeline::channel::channel_with_capacity(wake.clone(), 1);
    let (input, mut start) = super::pipeline::channel::channel::<super::input::Session>(wake.clone());
    let service: BufferInput = Box::new(move |policy| {
        use std::{future::Future, rc::Rc, task::{Context, Waker}, time::Duration};
        let mut history = super::readback_selection::History::default();
        let step = Rc::new(super::input::ServiceTiming::default());
        let mut session = None;
        Box::new(move || {
            if let Ok(job) = jobs.try_recv() {
                job.copy();
                #[cfg(feature = "dev-log")]
                super::gpu_diagnostics::report_downloads(false);
            }
            #[cfg(feature = "dev-log")]
            if !reported_close && jobs.is_drained() && incoming.drained() {
                    reported_close = true;
                    super::gpu_diagnostics::report_downloads(true);
                    crate::devlog::batch(|batch| {
                        crate::devlog::devlog!(batch; "fifo", "downloads={:?} selection={:?} frames={:?} input_start={:?} png_writes={:?}",
                            jobs.counts(), incoming.commands.counts(), incoming.frames.counts(), start.counts(), writes.counts());
                        for op in jobs.operation_counts() { crate::devlog::devlog!(batch; "fifo", "download={op:?}"); }
                        for op in incoming.commands.operation_counts().into_iter().chain(incoming.frames.operation_counts()) { crate::devlog::devlog!(batch; "fifo", "selection={op:?}"); }
                    });
            }
            if let Ok(request) = start.try_recv() {
                history.input_finished = false;
                session = Some(Box::pin(request.run(policy.clone(), step.clone())));
            }
            let mut delay = None;
            if let Some(input) = &mut session {
                step.wait.set(Duration::ZERO);
                if input.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_ready() {
                    session = None;
                    history.input_finished = true;
                } else {
                    delay = Some(step.wait.get());
                }
            }
            let snapshot = policy.still_snapshot();
            let result = incoming.deliver(&mut history, &snapshot, &worker, &policy).and_then(|()| {
                history.step(&worker, &policy, &snapshot, incoming.drained(), Instant::now(), writes.try_recv().ok(), step.pause.get())
            });
            match result {
                Ok(Some(deadline)) => {
                    let until = deadline.saturating_duration_since(Instant::now());
                    delay = Some(delay.map_or(until, |old| old.min(until)));
                }
                Ok(None) => {}
                Err(error) => {
                    worker.report_fault(crate::session::fault::FaultReport::attempt(
                        &error.to_error(crate::package::diagnostics::FailureComponent::Capture)));
                    history = Default::default();
                }
            }
            if !jobs.is_empty() || !incoming.empty() { Some(Duration::ZERO) } else {
                delay
            }
        })
    });
    Ok((BufferInputs { downloads, selection, wake, png_writes }, input, service))
}

pub(super) struct PendingCopy {
    lock: Option<Locked>,
    downloads: Downloads,
    result: Option<Receiver<Result<Copied, Rejected>>>,
    _mapped: pixels::Mapped,
    #[cfg(feature = "dev-log")] started: Instant,
}
impl PendingCopy {
    /// Safety: only call after poll returned this native job's successful byte count.
    pub unsafe fn finish(&mut self, written: Written, #[cfg(feature = "dev-log")] ready: Instant)
        -> Result<Arc<super::encode::nv12::Frame>, ProbeError> {
        // Only a completed native reply reaches here. A missing reply,
        // queue eviction or teardown always drops the lock unpublished.
        let lock = self.lock.take().expect("native download destination");
        unsafe { lock.finish(written, #[cfg(feature = "dev-log")] ready) }
    }

    pub fn poll(&mut self) -> Result<Option<Result<Copied, Rejected>>, ProbeError> {
        let reply = self.result.as_ref().expect("active copy reply");
        let value = poll_copy_reply(reply, &self.downloads);
        if !matches!(value, Ok(None)) { self.result = None; }
        value
    }
}

fn poll_copy_reply<T>(reply: &Receiver<Result<T, Rejected>>, downloads: &Downloads)
    -> Result<Option<Result<T, Rejected>>, ProbeError> {
    match reply.try_recv() {
        Ok(value) => Ok(Some(value)),
        Err(TryRecvError::Empty) => Ok(None),
        Err(TryRecvError::Disconnected) if downloads.is_closed() =>
            Err(super::unavailable("The CPU download thread disconnected")),
        Err(TryRecvError::Disconnected) => Ok(Some(Err(Rejected::Pressure))),
    }
}

#[test]
fn dropped_copy_is_terminal_but_does_not_close_the_worker() {
    let (downloads, queue) = download_queue(1).unwrap_or_else(|e| panic!("{e}"));
    let (tx, rx) = sync_channel::<Result<(), Rejected>>(1);
    assert!(matches!(poll_copy_reply(&rx, &downloads), Ok(None)));
    drop(tx);
    assert!(matches!(poll_copy_reply(&rx, &downloads), Ok(Some(Err(Rejected::Pressure)))));
    let (tx, rx) = sync_channel(1);
    tx.try_send(Ok(7u32)).unwrap();
    assert!(matches!(poll_copy_reply(&rx, &downloads), Ok(Some(Ok(7)))));
    drop(queue);
    drop(tx);
    assert!(poll_copy_reply(&rx, &downloads).is_err());
}

impl Drop for PendingCopy {
    fn drop(&mut self) {
        // Terminal cancellation may race the CPU reader. Unmap on the capture
        // thread only after its last read, even when the owner unwinds.
        if let Some(result) = self.result.take() {
            #[cfg(feature = "dev-log")]
            let start = {
                crate::devlog::devlog!("cpu_download", "phase=cancel_before_reply mapped_age_us={}", self.started.elapsed().as_micros());
                #[cfg(test)]
                {
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr(), "PERF_LAST phase=cpu_copy_cancel mapped_age_us={}", self.started.elapsed().as_micros());
                }
                Instant::now()
            };
            let _ = result.recv();
            #[cfg(feature = "dev-log")]
            super::gpu_diagnostics::record_wait("cpu_download_cancel", start.elapsed());
        }
    }
}

struct Pending {
    deadline: Instant,
    device: ID3D11Device,
    completion: Option<super::gpu_completion::Ticket>,
    #[cfg(any(test, feature = "dev-log"))] submitted: Instant,
    metadata: Arc<FrameMetadata>,
    row_bytes: usize,
}

pub(super) struct Readbacks {
    pub output: Option<super::readback_selection::Input>,
    pub bans: Arc<super::context::BanSnapshot>,
    pub downloads: Option<(Downloads, super::pipeline::Notify)>,
    pub completion: Option<std::rc::Rc<super::gpu_completion::Owner>>,
    #[cfg(feature = "dev-log")]
    completed_log: crate::devlog::RunLog,
    #[cfg(feature = "dev-log")]
    rejected_log: [crate::devlog::RunLog; 6],
    budget: std::rc::Rc<Budget>,
    pending: Option<Pending>,
}

impl Readbacks {
    pub fn new(budget: std::rc::Rc<Budget>) -> Self {
        Self { output: None, bans: Arc::default(), downloads: None, budget, pending: None, completion: None,
            #[cfg(feature = "dev-log")] completed_log: crate::devlog::RunLog::new("still_readback", "completed"),
            #[cfg(feature = "dev-log")] rejected_log: ["pressure", "epoch_mismatch", "approval_suppressed", "expired", "closed", "capture_failed"]
                .map(|name| crate::devlog::RunLog::new("still_readback", name)),
        }
    }

    pub fn budget(&self) -> &std::rc::Rc<Budget> { &self.budget }

    pub fn deadline(&self) -> Option<Instant> { self.pending.as_ref().map(|p| p.deadline) }

    pub fn has_pending(&self) -> bool { self.pending.is_some() }

    fn send(&self, stamp: super::readback_selection::FrameTime, result: Result<Pixels, Rejected>) -> Result<(), ProbeError> {
        let output = self.output.as_ref().ok_or_else(|| super::unavailable("Missing CPU still input"))?;
        if matches!(output.frames.send_counted(super::readback_selection::Message::Still(stamp, result, Instant::now()), |_| ()),
            super::pipeline::channel::Delivery::Closed) {
            return Err(super::unavailable("The CPU still input is closed"));
        }
        Ok(())
    }

    pub fn queue_oldest(&mut self, device: &ID3D11Device, images: &mut NativeImages) -> Result<(), ProbeError> {
        if self.has_pending() { return Ok(()); }
        while let Some(frame) = images.oldest_native() {
            if self.bans.rejects(frame) {
                let stamp = frame.into();
                images.release_oldest();
                self.send(stamp, Err(Rejected::ApprovalSuppressed))?;
                continue;
            }
            let prepared = if let Some(owner) = &self.completion {
                let Some(slot) = owner.prepare(device, super::gpu_completion::Kind::Still)? else { return Ok(()) };
                Some(slot)
            } else { None };
            let submitted = Instant::now();
            let row_bytes = image_bytes(frame.extent)
                .ok_or_else(|| super::unavailable("Invalid still extent"))? / frame.extent.height.get() as usize;
            let metadata = images.stage_oldest(prepared.is_none());
            let completion = prepared.map(|slot| slot.submit(images.context())).transpose()?;
            self.pending = Some(Pending {
                deadline: submitted + std::time::Duration::from_secs(3),
                device: device.clone(), completion, #[cfg(any(test, feature = "dev-log"))] submitted,
                metadata, row_bytes,
            });
            break;
        }
        Ok(())
    }

    pub fn poll(&mut self, images: &NativeImages, now: Instant) -> Result<(), ProbeError> {
        if let Some(owner) = &self.completion { owner.service()?; }
        let Some(pending) = &mut self.pending else { return Ok(()) };
        if self.bans.rejects(&pending.metadata) || now >= pending.deadline {
            let reason = if now >= pending.deadline { Rejected::Expired } else { Rejected::ApprovalSuppressed };
            let stamp = pending.metadata.as_ref().into();
            self.pending = None;
            return self.send(stamp, Err(reason));
        }
        if pending.completion.as_ref().is_some_and(|ticket| !ticket.ready()) { return Ok(()); }
        #[cfg(any(test, feature = "dev-log"))]
        let map_started = Instant::now();
        let mapped = pixels::map_after_completion(pending.completion.is_some(), || {
            pixels::map_rows(images.context(), &images.still_staging, pending.row_bytes,
                pending.metadata.extent.height.get() as usize,
                #[cfg(feature = "dev-log")] ["still_map", "still_rows", "still_unmap"])
        });
        let (guard, rows) = match mapped {
            Ok(Some(pair)) => pair,
            Ok(None) => {
                if let Some(owner) = &self.completion {
                    let prepared = owner.prepare(&pending.device, super::gpu_completion::Kind::Still)?
                        .ok_or_else(|| super::unavailable("The still completion slot is occupied"))?;
                    pending.completion = Some(prepared.submit(images.context())?);
                }
                return Ok(());
            }
            Err(error) => {
                self.cancel_epoch(Rejected::CaptureFailed);
                return Err(error);
            }
        };
        let pending = self.pending.take().expect("mapped staging source");
        let result = images.cpu.checkout().map(|mut bytes| {
            // The guard stays local and outlives every read, including unwinding.
            unsafe { copy_rows(rows.into_copy_chunks(), &mut bytes); }
            Pixels { metadata: (*pending.metadata).clone(), bytes }
        });
        drop(guard);
        #[cfg(any(test, feature = "dev-log"))]
        if result.is_ok() {
            self.budget.map_copy_max_us.set(self.budget.map_copy_max_us.get().max(u64::try_from(map_started.elapsed().as_micros()).unwrap_or(u64::MAX)));
            self.budget.completed.set(self.budget.completed.get().saturating_add(1));
            self.budget.delay_max_us.set(self.budget.delay_max_us.get().max(u64::try_from(pending.submitted.elapsed().as_micros()).unwrap_or(u64::MAX)));
            #[cfg(feature = "dev-log")]
            self.completed_log.note(|| format!("submit_to_ram_us={} map_copy_us={}", pending.submitted.elapsed().as_micros(), map_started.elapsed().as_micros()));
        }
        self.send(pending.metadata.as_ref().into(), result)
    }

    pub fn flush_diagnostics(&mut self) {
        #[cfg(feature = "dev-log")]
        { self.completed_log.summarize(); for log in &mut self.rejected_log { log.summarize(); } }
    }

    pub fn close(&mut self, reason: Rejected) {
        self.cancel_epoch(reason);
        self.flush_diagnostics();
    }

    pub fn cancel_epoch(&mut self, reason: Rejected) {
        if let Some(pending) = self.pending.take() {
            #[cfg(feature = "dev-log")]
            log_rejection(&mut self.rejected_log, "cancel_epoch", reason);
            let _ = self.send(pending.metadata.as_ref().into(), Err(reason));
        }
    }
}

impl Drop for Readbacks {
    fn drop(&mut self) {
        self.close(Rejected::Closed);
    }
}


#[cfg(test)]
pub(super) fn fixture_pixels(sequence: u64) -> Pixels {
    let extent = FrameExtent::new(8, 6).unwrap();
    let pool = CpuBuffers::new(image_bytes(extent).unwrap()).unwrap_or_else(|error| panic!("{error}"));
    let budget = std::rc::Rc::new(Budget::default());
    fixture_pixels_in(sequence, &pool, &budget)
}

#[cfg(test)]
pub(super) fn fixture_pixels_in(sequence: u64, pool: &CpuBuffers, budget: &std::rc::Rc<Budget>) -> Pixels {
    fixture_pixels_at(sequence, pool, budget, FrameExtent::new(8, 6).unwrap())
}

#[cfg(test)]
pub(super) fn fixture_pixels_at(sequence: u64, pool: &CpuBuffers, budget: &std::rc::Rc<Budget>, extent: FrameExtent) -> Pixels {
    use crate::{capture::frame::{CaptureColor, MonitorGeometry},
        protocol::{AdmissionEpoch, FrameId, GeometryId, CaptureEpoch, FrameSequence, GeometryEpoch, MonitorId, PhysicalRect, SessionTimeUs}};
    let mut buffer = pool.checkout().expect("fixture must use the shared pool");
    assert_eq!(Some(buffer.bytes.len()), image_bytes(extent));
    for pixel in buffer.bytes.chunks_exact_mut(4) { pixel.copy_from_slice(&[sequence as u8, 17, 93, 255]); }
    budget.prepare(extent).unwrap_or_else(|error| panic!("{error}"));
    let monitor = MonitorId(1);
    Pixels { metadata: FrameMetadata {
            capture_source: crate::package::metadata::SelectedSourceKind::Ordinary,
        id: FrameId { monitor, epoch: CaptureEpoch(1), sequence: FrameSequence(sequence) },
        geometry: MonitorGeometry { id: GeometryId { monitor, epoch: GeometryEpoch(1) },
            bounds: PhysicalRect::new(0, 0, i32::try_from(extent.width.get()).unwrap(), i32::try_from(extent.height.get()).unwrap()).unwrap(), dpi_x: None, dpi_y: None },
        admission: AdmissionEpoch(1), approval_generation: None,
        source_t_us: SessionTimeUs(sequence as i64 * 50_000), recv_t_us: SessionTimeUs(sequence as i64 * 50_000 + 100),
        source_uncertainty_us: None, color: CaptureColor::Sdr, extent,
    }, bytes: buffer }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_still_input_releases_the_actual_buffer() {
        let pool = CpuBuffers::new(8 * 6 * 4).unwrap_or_else(|e| panic!("{e}"));
        let budget = std::rc::Rc::new(Budget::default());
        let pixels = fixture_pixels_in(1, &pool, &budget);
        let mut readbacks = Readbacks::new(budget);
        let (output, input) = super::super::readback_selection::inputs(Default::default());
        readbacks.output = Some(output);
        drop(input);
        assert!(readbacks.send((&pixels.metadata).into(), Ok(pixels)).is_err());
        assert_eq!(pool.stock.len(), CPU_IMAGES);
    }

    #[cfg(feature = "dev-log")]
    #[test]
    fn readback_rejections_include_each_stage_and_typed_reason() {
        let cases = [("admission", Rejected::Closed),
            ("cpu_reservation", Rejected::Pressure), ("completion", Rejected::ApprovalSuppressed),
            ("poll", Rejected::Expired), ("map", Rejected::CaptureFailed), ("cancel_epoch", Rejected::EpochMismatch)];
        for (stage, reason) in cases {
            let output = crate::devlog::capture_fixture(|| {
                let mut logs = ["pressure", "epoch_mismatch", "approval_suppressed", "expired", "closed", "capture_failed"]
                    .map(|name| crate::devlog::RunLog::new("still_readback", name));
                log_rejection(&mut logs, stage, reason);
            });
            assert!(output.contains(&format!("stage={stage} reason={reason:?}")));
            assert!(!output.contains("frame_id="));
        }
    }

    #[test]
    fn twenty_retained_two_arrivals_and_pressure_release_real_storage_once() {
        let pool = CpuBuffers::new(24).unwrap_or_else(|error| panic!("{error}"));
        let held: Vec<_> = (0..BURST_IMAGES).map(|_| pool.checkout().unwrap()).collect();
        assert_eq!(pool.stock.len(), 2);
        let first = pool.checkout().unwrap();
        assert_eq!(pool.used(), 21);
        let second = pool.checkout().unwrap();
        assert_eq!(pool.used(), 22);
        assert!(matches!(pool.checkout(), Err(Rejected::Pressure)));
        let original = first.bytes.as_ptr();
        let alias = Arc::new(first);
        let owner = alias.clone();
        drop(alias);
        assert!(matches!(pool.checkout(), Err(Rejected::Pressure)));
        drop(owner);
        let returned = pool.checkout().unwrap();
        assert_eq!(returned.bytes.as_ptr(), original);
        assert_eq!(returned.bytes.len(), 24);
        drop((returned, second));
        assert_eq!(pool.stock.len(), 2);
        drop(held);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn closing_a_pool_cannot_return_old_pixels_to_a_new_extent() {
        let old = CpuBuffers::new(4).unwrap_or_else(|e| panic!("{e}"));
        let held = old.checkout().unwrap();
        let closed = old.fixture_released();
        drop(old);
        assert!(closed());
        let next = CpuBuffers::new(8).unwrap_or_else(|e| panic!("{e}"));
        drop(held);
        assert_eq!(next.stock.len(), CPU_IMAGES);
        assert_eq!(next.checkout().unwrap().bytes.len(), 8);
    }

    #[test]
    fn burst_budget_covers_ram_transfer_and_staging() {
        let extent = FrameExtent::new(3000, 2000).unwrap();
        let budget = std::rc::Rc::new(Budget::default());
        budget.prepare(extent).unwrap_or_else(|error| panic!("{error}"));
        let bytes = image_bytes(extent).unwrap();
        assert_eq!(bytes * CPU_IMAGES, 528_000_000);
        assert_eq!(bytes * BYTE_IMAGES, 648_000_000);
        let resized = FrameExtent::new(3840, 2160).unwrap();
        budget.prepare(resized).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(image_bytes(resized).unwrap() * CPU_IMAGES, 729_907_200);
    }
}

#[cfg(all(test, feature = "dev-log"))]
pub(super) fn fixture_download_worker(mut jobs: super::pipeline::channel::Receiver<VideoJob>) {
    jobs.bind();
    loop {
        if let Ok(job) = jobs.try_recv() { job.copy(); }
        else if jobs.is_drained() { break; }
        else { jobs.wait(None); }
    }
}
