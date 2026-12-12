use std::{
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    time::Instant,
};

use windows::Win32::Graphics::{
    Direct3D11::ID3D11Device,
};

use crate::{
    capture::frame::{FrameExtent, FrameMetadata},
    protocol::{AdmissionEpoch, FrameId, GeometryId},
};

use super::{ProbeError, native::{NativeFrame, NativeImages}, pixels};

const MAX_JOBS: usize = 256;
/// One isolated burst plus a public selection while private evidence waits.
pub(super) const BURST_IMAGES: usize = 20;
pub(super) const CPU_IMAGES: usize = BURST_IMAGES;
pub(super) const GPU_IMAGES: usize = 4;
const BYTE_IMAGES: usize = GPU_IMAGES + CPU_IMAGES + 1;

/// The raw burst buffers are allocated before capture admission.
/// Old-epoch pixels retain only their own allocation, not an idle old pool.
pub(super) struct CpuBuffers {
    records: std::cell::RefCell<FrameRecords>,
    stock: Arc<Stock>,
}

type Stock = concurrent_queue::ConcurrentQueue<Vec<u8>>;
type Source = (AdmissionEpoch, crate::package::revocation::timeline::Bounds);

// Capture keeps frame provenance and diagnostic classifications across PNG handoff.
struct FrameRecords {
    notify: Option<super::pipeline::Notify>,
    live: Vec<(Weak<()>, bool, Option<Source>)>,
    peaks: (usize, usize, usize),
}

impl FrameRecords {
    fn observe(&mut self) {
        let selected = self.live.iter().filter(|(_, selected, _)| *selected).count();
        self.peaks.0 = self.peaks.0.max(self.live.len());
        self.peaks.1 = self.peaks.1.max(selected);
        self.peaks.2 = self.peaks.2.max(self.live.len() - selected);
    }
}

/// Diagnostic classification follows the actual raw owner, including PNG.
/// A stale tag cannot reclassify a reused buffer: its weak reference names the original operation.
#[derive(Clone)]
pub(super) struct Category {
    token: Weak<()>,
}

impl CpuBuffers {
    fn current(&self) -> std::cell::RefMut<'_, FrameRecords> {
        let mut pool = self.records.borrow_mut();
        pool.live.retain(|entry| entry.0.strong_count() != 0);
        pool
    }

    pub fn classify(&self, updates: &[(Category, bool)]) {
        let mut pool = self.current();
        for (tag, selected) in updates {
            if let Some(entry) = pool.live.iter_mut().find(|entry| Weak::ptr_eq(&entry.0, &tag.token)) {
                entry.1 = *selected;
            }
        }
        pool.observe();
    }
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
        Ok(Self { stock, records: std::cell::RefCell::new(FrameRecords {
            notify: None, live: Vec::with_capacity(CPU_IMAGES), peaks: (0, 0, 0),
        }) })
    }

    fn reserve(&self, selected: bool, source: Option<Source>) -> Option<CpuBuffer> {
        if !self.available() { return None; }
        let mut pool = self.current();
        let token = Arc::new(());
        let category = Category { token: Arc::downgrade(&token) };
        pool.live.push((category.token.clone(), selected, source));
        pool.observe();
        Some(CpuBuffer { stock: Arc::downgrade(&self.stock), token: Some(token),
            notify: pool.notify.clone(), bytes: Vec::new(), category })
    }

    #[cfg(test)]
    fn take(&self, selected: bool, source: Option<Source>) -> Option<CpuBuffer> {
        let mut slot = self.reserve(selected, source)?;
        slot.checkout().ok()?;
        Some(slot)
    }

    pub fn connect_notifications(&self, notify: super::pipeline::Notify) { self.current().notify = Some(notify); }

    pub fn retained_sources(&self, sources: &mut Vec<Source>) {
        sources.extend(self.current().live.iter().filter_map(|entry| entry.2));
    }

    pub fn peaks(&self) -> (usize, usize, usize) { self.current().peaks }
    pub fn used(&self) -> usize { CPU_IMAGES - self.stock.len() }
    pub fn available(&self) -> bool { !self.stock.is_empty() }
}

struct CpuBuffer {
    stock: Weak<Stock>,
    token: Option<Arc<()>>,
    notify: Option<super::pipeline::Notify>,
    bytes: Vec<u8>,
    category: Category,
}

impl CpuBuffer {
    fn checkout(&mut self) -> Result<(), Rejected> {
        let stock = self.stock.upgrade().ok_or(Rejected::Closed)?;
        self.bytes = stock.pop().map_err(|_| Rejected::Pressure)?;
        Ok(())
    }
}

impl Drop for CpuBuffer {
    fn drop(&mut self) {
        // A new reservation may observe the returned allocation immediately.
        // Retire its old provenance and category before publishing the vacancy.
        drop(self.token.take());
        if !self.bytes.is_empty() && let Some(stock) = self.stock.upgrade() {
            // Every checked-out allocation owns one vacancy in this bounded queue.
            let returned = stock.push(std::mem::take(&mut self.bytes));
            debug_assert!(returned.is_ok());
        }
        if let Some(notify) = &self.notify { notify.publish(super::pipeline::Event::Png); }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Request {
    pub frame: FrameId,
    pub geometry: GeometryId,
    pub admission: AdmissionEpoch,
    pub deadline: Instant,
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
    _job: Reservation,
    _cpu: Bytes,
}

impl Pixels {
    pub fn category(&self) -> Category { self.bytes.category.clone() }

    pub fn bgra(&self) -> &[u8] {
        &self.bytes.bytes
    }
}

pub(super) struct Ticket {
    pub category: Option<Category>,
    result: Option<Receiver<Result<Arc<Pixels>, Rejected>>>,
}

impl Ticket {
    pub fn try_result(&mut self) -> Option<Result<Arc<Pixels>, Rejected>> {
        let result = match self.result.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(Rejected::Closed),
        };
        self.result = None;
        Some(result)
    }
}

struct Work {
    request: Request,
    result: SyncSender<Result<Arc<Pixels>, Rejected>>,
}


#[derive(Default)]
pub(super) struct Budget {
    closed: AtomicBool,
    jobs: AtomicUsize,
    bytes: AtomicUsize,
    limit: AtomicUsize,
    completed: AtomicU64,
    delay_max_us: AtomicU64,
    map_copy_max_us: AtomicU64,
}

pub(super) struct Bytes {
    budget: Arc<Budget>,
    length: usize,
}

impl Drop for Bytes {
    fn drop(&mut self) {
        self.budget.bytes.fetch_sub(self.length, Ordering::AcqRel);
    }
}

impl Budget {
    pub fn prepare(&self, extent: FrameExtent) -> Result<(), ProbeError> {
        let limit = image_bytes(extent).and_then(|bytes| bytes.checked_mul(BYTE_IMAGES))
            .ok_or_else(|| super::unavailable("The still burst byte budget overflows"))?;
        self.limit.fetch_max(limit, Ordering::AcqRel);
        Ok(())
    }

    pub fn statistics(&self) -> (u64, u64, u64) {
        (self.completed.load(Ordering::Acquire), self.delay_max_us.load(Ordering::Acquire), self.map_copy_max_us.load(Ordering::Acquire))
    }

    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Bytes, Rejected> {
        charge(&self.bytes, bytes, self.limit.load(Ordering::Acquire))?;
        Ok(Bytes { budget: self.clone(), length: bytes })
    }

    pub fn fits(&self, bytes: usize) -> bool {
        self.bytes.load(Ordering::Acquire).checked_add(bytes).is_some_and(|used| used <= self.limit.load(Ordering::Acquire))
    }
}

pub(super) fn image_bytes(extent: FrameExtent) -> Option<usize> {
    (extent.width.get() as usize).checked_mul(4)?.checked_mul(extent.height.get() as usize)
}

struct Reservation(Arc<Budget>);

impl Reservation {
    fn job(budget: &Arc<Budget>) -> Result<Self, Rejected> {
        charge(&budget.jobs, 1, MAX_JOBS)?;
        Ok(Self(Arc::clone(budget)))
    }
}

fn charge(counter: &AtomicUsize, amount: usize, limit: usize) -> Result<(), Rejected> {
    counter.try_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
        count.checked_add(amount).filter(|value| *value <= limit)
    }).map(|_| ()).map_err(|_| Rejected::Pressure)
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

type Copied = Result<Arc<Pixels>, Rejected>;

pub(super) enum DownloadJob {
    Still(StillJob),
    Video(VideoJob),
    Selected(super::still_png::SelectedPng),
    Promote(super::still_png::Promotion),
}

impl DownloadJob {
    pub fn evicted(&self) {
        if let Self::Selected(job) = self { job.evicted.set(true); }
    }
}

pub(super) struct StillJob {
    rows: Option<pixels::Rows>,
    pixels: Option<Pixels>,
    result: SyncSender<Copied>,
    notify: super::pipeline::Notify,
}

impl StillJob {
    fn copy(mut self) -> bool {
        let rows = self.rows.take().expect("queued mapped rows");
        let mut pixels = self.pixels.take().expect("reserved still frame");
        // PendingCopy retains the map on the capture thread until this
        // response (or sender disconnection after unwinding).
        let result = pixels.bytes.checkout().map(|()| {
            unsafe { copy_rows(rows, &mut pixels.bytes); }
            Arc::new(pixels)
        });
        let copied = result.is_ok();
        let _ = self.result.try_send(result);
        copied
    }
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

impl Drop for StillJob {
    fn drop(&mut self) {
        // Eviction drops an untouched job. Wake after publishing its outcome.
        if self.rows.is_some() {
            let _ = self.result.try_send(Err(Rejected::Pressure));
        } else if std::thread::panicking() {
            let _ = self.result.try_send(Err(Rejected::CaptureFailed));
        }
        self.notify.publish(super::pipeline::Event::Gpu);
    }
}

pub(super) struct VideoJob {
    rows: Option<pixels::Rows>,
    capacity: usize,
    result: SyncSender<Result<Arc<[u8]>, Rejected>>,
    notify: super::pipeline::Notify,
}
impl VideoJob {
    fn copy(mut self) {
        let rows = self.rows.take().expect("queued NV12 rows");
        let mut packed = Vec::with_capacity(self.capacity);
        // PendingCopy holds the staging map until this reply.
        unsafe { rows.for_each(|row| packed.extend_from_slice(row)); }
        let _ = self.result.try_send(Ok(packed.into()));
    }
}
impl Drop for VideoJob {
    fn drop(&mut self) {
        if self.rows.is_some() { let _ = self.result.try_send(Err(Rejected::Pressure)); }
        else if std::thread::panicking() { let _ = self.result.try_send(Err(Rejected::CaptureFailed)); }
        self.notify.publish(super::pipeline::Event::Gpu);
    }
}

pub(super) fn download_video(downloads: &Downloads, notify: &super::pipeline::Notify,
    mapped: pixels::Mapped, rows: pixels::Rows, capacity: usize,
) -> Result<PendingCopy<Arc<[u8]>>, ProbeError> {
    let (reply, result) = sync_channel(1);
    let pending = PendingCopy { result: Some(result), _mapped: mapped, started: Instant::now() };
    let job = VideoJob { rows: Some(rows), capacity, result: reply, notify: notify.clone() };
    if matches!(downloads.send_counted(DownloadJob::Video(job), DownloadJob::evicted), super::pipeline::channel::Delivery::Closed) {
        return Err(super::unavailable("The CPU download queue is closed"));
    }
    Ok(pending)
}

pub(super) type Downloads = super::pipeline::channel::Sender<DownloadJob>;
#[cfg(test)]
pub(super) fn download_queue(monitors: usize) -> Result<(Downloads, super::pipeline::channel::Receiver<DownloadJob>), ProbeError> {
    download_queue_with_wake(monitors, Default::default())
}
fn download_queue_with_wake(monitors: usize, wake: Arc<super::pipeline::Wake>)
    -> Result<(Downloads, super::pipeline::channel::Receiver<DownloadJob>), ProbeError> {
    // A queued still copy or PNG handoff pins one of the monitor's CPU_IMAGES
    // buffers. WorkStage transfers each ready frame once, including aliased
    // event slots. The recording converter and format probe each have at
    // most one NV12 download. Capacity here counts descriptors, not images.
    let capacity = monitors.checked_mul(CPU_IMAGES + 2)
        .filter(|&n| n != 0).ok_or_else(|| super::unavailable("Invalid monitor count for CPU download"))?;
    Ok(super::pipeline::channel::channel_with_capacity(wake, capacity))
}

pub(super) type DrainSender = super::pipeline::channel::Sender<Vec<super::controller::StillDrainUpdate>>;

/// Capture holds the inboxes until all mapped CPU reads have finished.
pub(super) struct BufferInputs {
    pub downloads: Downloads,
    pub selection: super::readback_selection::Input,
    pub png_writes: super::pipeline::channel::Sender<Instant>,
    pub progress: super::pipeline::channel::Receiver<Instant>,
    pub selected: Vec<(super::pipeline::channel::Sender<Option<Instant>>, DrainSender)>,
    pub drained: Receiver<()>,
}

type BufferInput = Box<dyn FnOnce(std::rc::Rc<super::context::FramePolicy>) -> screen_fix_native_observation::events::BufferStep + Send>;

pub(super) fn buffer_service(worker: super::controller::WorkerSession, monitors: usize, notify: super::pipeline::Notify, event: Arc<screen_fix_native_observation::wake::WakeEvent>)
    -> Result<(BufferInputs, super::pipeline::channel::Sender<super::input::Session>, BufferInput), ProbeError> {
    let wake = Arc::new(super::pipeline::Wake::for_messages(event));
    notify.connect_buffer(&wake);
    let (downloads, mut jobs) = download_queue_with_wake(monitors, wake.clone())?;
    let (selection, mut commands) = super::pipeline::channel::channel_with_capacity(wake.clone(), super::native::RECORDS);
    let (done, drained) = std::sync::mpsc::sync_channel(1);
    let mut done = Some(done);
    let mut history = super::readback_selection::History::default();
    let (png_writes, mut writes) = super::pipeline::channel::channel_with_capacity(wake.clone(), 1);
    let (progress_tx, progress) = super::pipeline::channel::channel_with_capacity(Default::default(), 1);
    let (selected, mut monitors): (Vec<_>, Vec<_>) = (0..monitors).map(|_| {
        let (send, receive) = super::pipeline::channel::channel_with_capacity::<Option<Instant>>(wake.clone(), 1);
        let (drain, changes) = super::pipeline::channel::channel_with_capacity::<Vec<super::controller::StillDrainUpdate>>(wake.clone(), 1);
        ((send, drain), (receive, None, changes, None::<super::controller::StillDrainUpdate>))
    }).unzip();
    let (input, mut start) = super::pipeline::channel::channel::<super::input::Session>(wake);
    let service: BufferInput = Box::new(move |policy| {
        use std::{cell::Cell, future::Future, rc::Rc, task::{Context, Waker}, time::Duration};
        let next = Rc::new(Cell::new(Duration::ZERO));
        let mut session = None;
        let mut last_progress = Instant::now();
        let mut reported = false;
        Box::new(move || {
            if let Ok(command) = commands.try_recv() { history.receive(command); }
            let mut progressed = None;
            if let Ok(job) = jobs.try_recv() {
                match job {
                    DownloadJob::Still(job) => { if job.copy() { progressed = Some(Instant::now()); } }
                    DownloadJob::Video(job) => job.copy(),
                    DownloadJob::Selected(job) => { if job.submit() { progressed = Some(Instant::now()); } }
                    DownloadJob::Promote(update) => update.submit(),
                }
            }
            // Sample the comparison time first. A write published before that
            // instant is already available when we consume the latest value.
            let now = Instant::now();
            let mut earliest = None;
            for (input, active, _, _) in &mut monitors {
                if let Ok(value) = input.try_recv() { *active = value; }
                if input.is_closed() { *active = None; }
                if let Some(at) = *active {
                    earliest = Some(earliest.map_or(at, |old: Instant| old.min(at)));
                }
            }
            if let Ok(written) = writes.try_recv() {
                progressed = Some(progressed.map_or(written, |at| at.max(written)));
            }
            if let Some(at) = progressed {
                last_progress = last_progress.max(at);
                progress_tx.send_merged(at, |latest, earlier| *latest = (*latest).max(earlier));
                notify.publish(super::pipeline::Event::Png);
            }
            for (_, active, changes, current) in &mut monitors {
                if let Ok(batch) = changes.try_recv() {
                    for change in batch {
                        if change.finished {
                            *current = None;
                            worker.report_still_drain(change);
                        } else {
                            let mut change = change;
                            change.at = change.at.max(last_progress + super::still_png::PROGRESS_WAIT);
                            worker.report_still_drain(change);
                            *current = Some(change);
                        }
                    }
                }
                if let (Some(since), Some(update)) = (*active, current.as_mut()) {
                    let until = since.max(last_progress) + super::still_png::PROGRESS_WAIT;
                    if until > update.at {
                        update.at = until;
                        worker.report_still_drain(*update);
                    }
                }
            }
            let deadline = earliest.filter(|_| !reported)
                .map(|active| active.max(last_progress) + super::still_png::PROGRESS_WAIT);
            if deadline.is_some_and(|at| now >= at) {
                reported = true;
                let error = super::unavailable("The still pipeline made no readback or PNG write progress for 15 seconds");
                worker.report_fault(crate::session::fault::FaultReport::attempt(
                    &error.to_error(crate::package::diagnostics::FailureComponent::Capture)));
            }
            if jobs.is_closed() && commands.is_closed() && jobs.is_empty() && commands.is_empty()
                && let Some(done) = done.take() { let _ = done.try_send(()); }
            if let Ok(request) = start.try_recv() {
                session = Some(Box::pin(request.run(policy.clone(), next.clone())));
            }
            let mut delay = None;
            if let Some(input) = &mut session {
                next.set(Duration::ZERO);
                if input.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_ready() {
                    session = None;
                } else {
                    delay = Some(next.get());
                }
            }
            if !jobs.is_empty() || !commands.is_empty() { Some(Duration::ZERO) } else {
                delay.into_iter().chain(deadline.filter(|_| !reported).map(|at| at.saturating_duration_since(Instant::now()))).min()
            }
        })
    });
    Ok((BufferInputs { downloads, selection, drained, png_writes, progress, selected }, input, service))
}

pub(super) struct PendingCopy<T> {
    result: Option<Receiver<Result<T, Rejected>>>,
    _mapped: pixels::Mapped,
    started: Instant,
}
impl<T> PendingCopy<T> {
    pub fn poll(&mut self) -> Result<Option<Result<T, Rejected>>, ProbeError> {
        match self.result.as_ref().expect("active copy reply").try_recv() {
            Ok(result) => { self.result = None; Ok(Some(result)) }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(super::unavailable("The CPU download thread disconnected")),
        }
    }
}
impl<T> Drop for PendingCopy<T> {
    fn drop(&mut self) {
        // Terminal cancellation may race the CPU reader. Unmap on the capture
        // thread only after its last read, even when the owner unwinds.
        if let Some(result) = self.result.take() { let _ = result.recv(); }
    }
}

struct Pending {
    copying: Option<PendingCopy<Arc<Pixels>>>,
    device: ID3D11Device,
    completion: Option<super::gpu_completion::Ticket>,
    submitted: Instant,
    work: Option<Work>,
    expired: bool,
    metadata: FrameMetadata,
    row_bytes: usize,
    pixels: Option<Pixels>,
}

pub(super) struct Readbacks {
    pub selection: Option<super::readback_selection::Input>,
    pub downloads: Option<(Downloads, super::pipeline::Notify)>,
    pub completion: Option<std::rc::Rc<super::gpu_completion::Owner>>,
    #[cfg(feature = "dev-log")]
    completed_log: crate::devlog::RunLog,
    #[cfg(feature = "dev-log")]
    rejected_log: [crate::devlog::RunLog; 6],
    budget: Arc<Budget>,
    pending: Option<Pending>,
}

impl Readbacks {
    pub fn new(budget: Arc<Budget>) -> Self {
        Self { selection: None, downloads: None, budget, pending: None, completion: None,
            #[cfg(feature = "dev-log")] completed_log: crate::devlog::RunLog::new("still_readback", "completed"),
            #[cfg(feature = "dev-log")] rejected_log: ["pressure", "epoch_mismatch", "approval_suppressed", "expired", "closed", "capture_failed"]
                .map(|name| crate::devlog::RunLog::new("still_readback", name)),
        }
    }

    pub fn budget(&self) -> &Arc<Budget> { &self.budget }

    pub fn deadline(&self) -> Option<Instant> { self.pending.as_ref().filter(|p| !p.expired).and_then(|p| p.work.as_ref()).map(|w| w.request.deadline) }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the budget takes a readback of the frame: its CPU image, and a
    /// staging texture unless one of the same extent is kept.
    pub fn fits(&self, frame: &NativeFrame, images: &NativeImages) -> bool {
        images.cpu.available() && image_bytes(frame.metadata.extent)
            .is_some_and(|bytes| self.budget.fits(bytes))
    }

    /// Submit an exact owner-local lease, even after history eviction.
    /// A busy staging slot leaves the lease with the monitor scheduler.
    pub fn try_retained(
        &mut self, request: Request, frame: &NativeFrame, device: &ID3D11Device, images: &NativeImages, selected: bool,
    ) -> Result<Option<Result<Ticket, Rejected>>, ProbeError> {
        if self.pending.is_some() || self.completion.as_ref().is_some_and(|owner| !owner.available(super::gpu_completion::Kind::Still)) || !images.cpu.available() {
            return Ok(None);
        }
        if self.budget.closed.load(Ordering::Acquire) {
            #[cfg(feature = "dev-log")]
            log_rejection(&mut self.rejected_log, "admission", Rejected::Closed);
            return Ok(Some(Err(Rejected::Closed)));
        }
        if !frame.metadata.covered() {
            #[cfg(feature = "dev-log")]
            log_rejection(&mut self.rejected_log, "admission", Rejected::ApprovalSuppressed);
            return Ok(Some(Err(Rejected::ApprovalSuppressed)));
        }
        if request.frame != frame.metadata.id || request.geometry != frame.metadata.geometry.id
            || request.admission != frame.metadata.admission
        {
            #[cfg(feature = "dev-log")]
            log_rejection(&mut self.rejected_log, "admission", Rejected::EpochMismatch);
            return Ok(Some(Err(Rejected::EpochMismatch)));
        }
        let budget = match Reservation::job(&self.budget) {
            Ok(budget) => budget,
            Err(reason) => {
                #[cfg(feature = "dev-log")]
                log_rejection(&mut self.rejected_log, "job_reservation", reason);
                return Ok(Some(Err(reason)));
            },
        };
        let (reply, result) = sync_channel(1);
        let work = Work { request, result: reply };
        let category = self.submit_frame(work, budget, device, images, frame, selected)?;
        Ok(Some(Ok(Ticket { result: Some(result), category })))
    }

    fn submit_frame(
        &mut self, work: Work, budget: Reservation, _device: &ID3D11Device, images: &NativeImages, frame: &NativeFrame, selected: bool,
    ) -> Result<Option<Category>, ProbeError> {
        let extent = frame.metadata.extent;
        let Some(byte_count) = image_bytes(extent) else {
            #[cfg(feature = "dev-log")]
            log_rejection(&mut self.rejected_log, "extent", Rejected::Pressure);
            let _ = work.result.try_send(Err(Rejected::Pressure));
            return Ok(None);
        };
        let row_bytes = byte_count / extent.height.get() as usize;
        // Both representations count against the same per-monitor limit as
        // distinct pinned native frames.
        let cpu_bytes = match self.budget.reserve(byte_count) {
            Ok(bytes) => bytes,
            Err(reason) => {
                #[cfg(feature = "dev-log")]
                log_rejection(&mut self.rejected_log, "cpu_reservation", reason);
                let _ = work.result.try_send(Err(reason));
                return Ok(None);
            }
        };
        let buffer = images.cpu.reserve(selected, frame.metadata.retained_source()).ok_or_else(|| super::unavailable("The reserved still CPU buffer is unavailable"))?;
        let category = buffer.category.clone();
        let prepared = self.completion.as_ref().map(|owner| owner.prepare(_device, super::gpu_completion::Kind::Still)).transpose()?.flatten();
        if self.completion.is_some() && prepared.is_none() { return Err(super::unavailable("The still completion slot is occupied")); }
        let submitted = Instant::now();
        frame.copy_into(images.context(), &images.still_staging);
        let completion = prepared.map(|prepared| prepared.submit(images.context())).transpose()?;
        self.pending = Some(Pending { copying: None, device: _device.clone(), completion, submitted, work: Some(work), expired: false, metadata: frame.metadata.clone(),
            row_bytes, pixels: Some(Pixels { metadata: frame.metadata.clone(), bytes: buffer, _job: budget, _cpu: cpu_bytes }) });
        Ok(Some(category))
    }

    pub fn poll(&mut self, images: &NativeImages, now: Instant) -> Result<(), ProbeError> {
        if let Some(owner) = &self.completion { owner.service()?; }
        let Some(pending) = &mut self.pending else { return Ok(()) };
        if !pending.expired && let Some(work) = &pending.work {
            let rejection = if !pending.metadata.covered() {
                Some(Rejected::ApprovalSuppressed)
            } else {
                (now >= work.request.deadline).then_some(Rejected::Expired)
            };
            if let Some(reason) = rejection {
                #[cfg(feature = "dev-log")]
                log_rejection(&mut self.rejected_log, "poll", reason);
                let _ = work.result.try_send(Err(reason));
                pending.expired = true;
            }
        }
        if pending.completion.as_ref().is_some_and(|ticket| !ticket.ready()) { return Ok(()); }
        let map_started = pending.copying.as_ref().map_or_else(Instant::now, |copy| copy.started);
        let mut completed_pixels = None;
        let maps = if let Some(copy) = &mut pending.copying {
            let Some(result) = copy.poll()? else { return Ok(()) };
            pending.copying = None; // Unmap before reusing this monitor's staging texture.
            match result {
                Ok(pixels) => completed_pixels = Some(pixels),
                Err(Rejected::CaptureFailed) => return Err(super::unavailable("The CPU download thread failed")),
                Err(reason) => {
                    if !pending.expired && let Some(work) = pending.work.take() { let _ = work.result.try_send(Err(reason)); }
                    self.pending = None;
                    return Ok(());
                }
            }
            Ok(true)
        } else {
            let mapped = pixels::map_rows(images.context(), &images.still_staging, pending.row_bytes,
                pending.metadata.extent.height.get() as usize,
                #[cfg(feature = "dev-log")] ["still_map", "still_rows", "still_unmap"]);
            match mapped {
                Ok(None) => Ok(false),
                Err(error) => Err(error),
                Ok(Some((guard, rows))) => {
                    if !pending.expired {
                        let mut pixels = pending.pixels.take().expect("a pending readback owns its frame");
                        if let Some((downloads, notify)) = &self.downloads {
                            let (reply, result) = sync_channel(1);
                            pending.copying = Some(PendingCopy { result: Some(result), _mapped: guard, started: map_started });
                            let sent = downloads.send_counted(
                                DownloadJob::Still(StillJob { rows: Some(rows), pixels: Some(pixels), result: reply, notify: notify.clone() }), DownloadJob::evicted);
                            if matches!(sent, super::pipeline::channel::Delivery::Closed) {
                                return Err(super::unavailable("The CPU download queue is closed"));
                            }
                            return Ok(());
                        }
                        // Isolated GPU fixtures have no recording's download thread.
                        pixels.bytes.checkout().map_err(|_| super::unavailable("The fixture CPU buffer pool is unavailable"))?;
                        unsafe { copy_rows(rows, &mut pixels.bytes); }
                        completed_pixels = Some(Arc::new(pixels));
                    }
                    drop(guard);
                    Ok(true)
                }
            }
        };
        match maps {
            Ok(false) => {
                if let Some(owner) = &self.completion {
                    let prepared = owner.prepare(&pending.device, super::gpu_completion::Kind::Still)?
                        .ok_or_else(|| super::unavailable("The still completion slot is occupied"))?;
                    pending.completion = Some(prepared.submit(images.context())?);
                }
                return Ok(());
            },
            Err(error) => {
                crate::devlog::devlog!("still_readback", "error component=capture stage=map message={error}");
                if !pending.expired && let Some(work) = &pending.work {
                    #[cfg(feature = "dev-log")]
                    log_rejection(&mut self.rejected_log, "map", Rejected::CaptureFailed);
                    let _ = work.result.try_send(Err(Rejected::CaptureFailed));
                    pending.expired = true;
                }
                return Err(error);
            }
            Ok(true) => {
                self.budget.map_copy_max_us.fetch_max(u64::try_from(map_started.elapsed().as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
            }
        }
        if !pending.expired && let Some(work) = pending.work.take() {
            let result = if !pending.metadata.covered() {
                #[cfg(feature = "dev-log")]
                log_rejection(&mut self.rejected_log, "completion", Rejected::ApprovalSuppressed);
                Err(Rejected::ApprovalSuppressed)
            } else {
                #[cfg(feature = "dev-log")]
                self.completed_log.note(|| format!("submit_to_ram_us={} map_copy_us={} packed_bytes={} ram_used={}", pending.submitted.elapsed().as_micros(), map_started.elapsed().as_micros(), pending.row_bytes * pending.metadata.extent.height.get() as usize, images.cpu.used()));
                self.budget.completed.fetch_add(1, Ordering::Relaxed);
                self.budget.delay_max_us.fetch_max(u64::try_from(pending.submitted.elapsed().as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
                let pixels = completed_pixels.expect("successful download returned its frame");
                if let Some(input) = &self.selection {
                    input.send(super::readback_selection::Message::Ready(pixels.metadata.id, Arc::downgrade(&pixels)));
                }
                Ok(pixels)
            };
            let _ = work.result.try_send(result);
        }
        self.pending = None;
        Ok(())
    }

    pub fn flush_diagnostics(&mut self) {
        #[cfg(feature = "dev-log")]
        { self.completed_log.summarize(); for log in &mut self.rejected_log { log.summarize(); } }
    }

    pub fn close(&mut self, reason: Rejected) {
        self.budget.closed.store(true, Ordering::Release);
        self.cancel_epoch(reason);
        self.flush_diagnostics();
    }

    pub fn cancel_epoch(&mut self, reason: Rejected) {
        if let Some(work) = self.pending.take().filter(|pending| !pending.expired).and_then(|pending| pending.work) {
            #[cfg(feature = "dev-log")]
            log_rejection(&mut self.rejected_log, "cancel_epoch", reason);
            let _ = work.result.try_send(Err(reason));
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
    let budget = Arc::new(Budget::default());
    fixture_pixels_in(sequence, &pool, &budget)
}

#[cfg(test)]
pub(super) fn fixture_pixels_in(sequence: u64, pool: &CpuBuffers, budget: &Arc<Budget>) -> Pixels {
    use crate::{capture::frame::{CaptureColor, MonitorGeometry},
        protocol::{CaptureEpoch, FrameSequence, GeometryEpoch, MonitorId, PhysicalRect, SessionTimeUs}};
    let extent = FrameExtent::new(8, 6).unwrap();
    let mut buffer = pool.take(false, None).expect("fixture must use the shared twenty-slot pool");
    for pixel in buffer.bytes.chunks_exact_mut(4) { pixel.copy_from_slice(&[sequence as u8, 17, 93, 255]); }
    budget.prepare(extent).unwrap_or_else(|error| panic!("{error}"));
    let monitor = MonitorId(1);
    Pixels { metadata: FrameMetadata {
            capture_source: crate::package::metadata::SelectedSourceKind::Ordinary,
        id: FrameId { monitor, epoch: CaptureEpoch(1), sequence: FrameSequence(sequence) },
        geometry: MonitorGeometry { id: GeometryId { monitor, epoch: GeometryEpoch(1) },
            bounds: PhysicalRect::new(0, 0, 8, 6).unwrap(), dpi_x: None, dpi_y: None },
        admission: AdmissionEpoch(1), approval_generation: None, coverage: None,
        source_t_us: SessionTimeUs(sequence as i64 * 50_000), recv_t_us: SessionTimeUs(sequence as i64 * 50_000 + 100),
        source_uncertainty_us: None, color: CaptureColor::Sdr, extent,
    }, bytes: buffer, _job: Reservation::job(budget).unwrap(), _cpu: budget.reserve(image_bytes(extent).unwrap()).unwrap() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_swap_does_not_invent_an_intermediate_peak() {
        let pool = CpuBuffers::new(4).unwrap_or_else(|e| panic!("{e}"));
        let a = pool.take(false, None).unwrap();
        let b = pool.take(true, None).unwrap();
        assert_eq!(pool.peaks(), (2, 1, 1));
        pool.classify(&[(a.category.clone(), true), (b.category.clone(), false)]);
        assert_eq!(pool.peaks(), (2, 1, 1));
    }

    #[cfg(feature = "dev-log")]
    #[test]
    fn readback_rejections_include_each_stage_and_typed_reason() {
        let cases = [("admission", Rejected::Closed), ("job_reservation", Rejected::Pressure),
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
    fn physical_peaks_survive_short_lived_owners_and_reclassification() {
        let pool = CpuBuffers::new(4).unwrap_or_else(|e| panic!("{e}"));
        let selected = pool.take(true, None).unwrap();
        let unknown = pool.take(false, None).unwrap();
        assert_eq!(pool.peaks(), (2, 1, 1));
        let stale = unknown.category.clone();
        pool.classify(&[(stale.clone(), true)]);
        assert_eq!(pool.peaks(), (2, 2, 1));
        // Metadata aliases do not return a permit; the actual CPU owner does.
        drop(stale.clone());
        assert_eq!(pool.used(), 2);
        drop((selected, unknown));
        assert_eq!(pool.used(), 0);
        assert_eq!(pool.peaks(), (2, 2, 1));
        let new = pool.take(false, None).unwrap();
        pool.classify(&[(stale.clone(), true)]);
        let current = pool.current();
        assert_eq!(current.live.len(), 1);
        assert!(Weak::ptr_eq(&current.live[0].0, &new.category.token));
        assert!(!current.live[0].1);
        let other = CpuBuffers::new(4).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(other.peaks(), (0, 0, 0));
    }

    #[test]
    fn twenty_raw_buffers_return_only_when_owner_releases_them() {
        let pool = CpuBuffers::new(24).unwrap_or_else(|error| panic!("{error}"));
        let mut held: Vec<_> = (0..BURST_IMAGES).map(|_| pool.take(false, None).unwrap()).collect();
        assert!(!pool.available());
        assert!(pool.take(false, None).is_none());
        let last = held.pop().unwrap();
        let original = last.bytes.as_ptr();
        let stale = last.category.clone();
        let alias = Arc::new(last);
        let owner = alias.clone();
        drop(alias);
        assert!(!pool.available());
        drop(owner);
        assert!(pool.available());
        assert!(stale.token.upgrade().is_none());
        let returned = pool.take(false, None).unwrap();
        assert_eq!(returned.bytes.as_ptr(), original);
        assert_eq!(returned.bytes.len(), 24);
        assert!(!pool.available());
        pool.classify(&[(stale, true)]);
        assert_eq!(pool.peaks(), (BURST_IMAGES, 0, BURST_IMAGES));
        drop((held, returned));
        assert_eq!(pool.used(), 0);
        assert!(pool.current().live.is_empty());
    }

    #[test]
    fn burst_budget_covers_ram_transfer_and_staging() {
        let extent = FrameExtent::new(3000, 2000).unwrap();
        let budget = Arc::new(Budget::default());
        budget.prepare(extent).unwrap_or_else(|error| panic!("{error}"));
        let bytes = image_bytes(extent).unwrap();
        let held: Vec<_> = (0..CPU_IMAGES + GPU_IMAGES + 1).map(|_| budget.reserve(bytes).unwrap()).collect();
        assert!(!budget.fits(1));
        drop(held);
        assert!(budget.fits(bytes * (CPU_IMAGES + GPU_IMAGES + 1)));
    }
}
