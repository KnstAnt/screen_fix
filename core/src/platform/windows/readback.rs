use std::{
    sync::{
        Arc, Mutex, Weak, PoisonError,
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
pub(super) struct CpuBuffers(Arc<Mutex<CpuPool>>);

type Source = (AdmissionEpoch, crate::package::revocation::timeline::Bounds);

struct CpuPool {
    notify: Option<super::pipeline::Notify>,
    free: Vec<Vec<u8>>,
    live: Vec<(u64, bool, Option<Source>)>,
    next: u64,
    peaks: (usize, usize, usize),
}

impl CpuPool {
    fn observe(&mut self) {
        let selected = self.live.iter().filter(|(_, selected, _)| *selected).count();
        self.peaks.0 = self.peaks.0.max(self.live.len());
        self.peaks.1 = self.peaks.1.max(selected);
        self.peaks.2 = self.peaks.2.max(self.live.len() - selected);
    }
}

/// Diagnostic classification follows the actual raw owner, including PNG.
/// A stale tag cannot reclassify a reused buffer: allocation tokens never repeat.
#[derive(Clone)]
pub(super) struct Category {
    pool: Weak<Mutex<CpuPool>>,
    token: u64,
}
impl Category {
    pub fn update_all(updates: &[(Self, bool)]) {
        let mut applied: Vec<Weak<Mutex<CpuPool>>> = Vec::new();
        for (tag, _) in updates {
            if applied.iter().any(|pool| Weak::ptr_eq(pool, &tag.pool)) { continue; }
            applied.push(tag.pool.clone());
            if let Some(pool) = tag.pool.upgrade() {
                let mut pool = pool.lock().unwrap_or_else(PoisonError::into_inner);
                for (update, selected) in updates.iter().filter(|(update, _)| Weak::ptr_eq(&update.pool, &tag.pool)) {
                    if let Some((_, category, _)) = pool.live.iter_mut().find(|(id, _, _)| *id == update.token) {
                        *category = *selected;
                    }
                }
                // No mixed old/new classification is observable as a false peak.
                pool.observe();
            }
        }
    }

    #[cfg(test)]
    pub fn selected(&self, selected: bool) { Self::update_all(&[(self.clone(), selected)]); }
}

impl CpuBuffers {
    #[cfg(test)]
    pub fn fixture_released(&self) -> Box<dyn Fn() -> bool> {
        let weak = Arc::downgrade(&self.0); Box::new(move || weak.upgrade().is_none())
    }

    pub fn new(bytes: usize) -> Result<Self, ProbeError> {
        let mut buffers = Vec::with_capacity(CPU_IMAGES);
        for _ in 0..CPU_IMAGES {
            let mut buffer = Vec::new();
            buffer.try_reserve_exact(bytes).map_err(|_| super::unavailable("Reserve the still burst CPU buffers"))?;
            buffer.resize(bytes, 0);
            buffers.push(buffer);
        }
        Ok(Self(Arc::new(Mutex::new(CpuPool { notify: None, free: buffers, live: Vec::with_capacity(CPU_IMAGES), next: 0, peaks: (0, 0, 0) }))))
    }

    fn take(&self, selected: bool, source: Option<Source>) -> Option<CpuBuffer> {
        let mut pool = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let token = pool.next.checked_add(1)?;
        let bytes = pool.free.pop()?;
        pool.next = token;
        pool.live.push((token, selected, source));
        pool.observe();
        Some(CpuBuffer { bytes, category: Category { pool: Arc::downgrade(&self.0), token } })
    }

    pub fn connect_notifications(&self, notify: super::pipeline::Notify) { self.0.lock().unwrap_or_else(PoisonError::into_inner).notify = Some(notify); }

    pub fn retained_sources(&self, sources: &mut Vec<Source>) {
        sources.extend(self.0.lock().unwrap_or_else(PoisonError::into_inner).live.iter().filter_map(|entry| entry.2));
    }

    pub fn peaks(&self) -> (usize, usize, usize) { self.0.lock().unwrap_or_else(PoisonError::into_inner).peaks }
    pub fn used(&self) -> usize { self.0.lock().unwrap_or_else(PoisonError::into_inner).live.len() }
    pub fn available(&self) -> bool { !self.0.lock().unwrap_or_else(PoisonError::into_inner).free.is_empty() }
}

struct CpuBuffer {
    bytes: Vec<u8>,
    category: Category,
}

impl Drop for CpuBuffer {
    fn drop(&mut self) {
        if let Some(pool) = self.category.pool.upgrade() {
            let mut pool = pool.lock().unwrap_or_else(PoisonError::into_inner);
            pool.live.retain(|(token, _, _)| *token != self.category.token);
            pool.free.push(std::mem::take(&mut self.bytes));
            let notify = pool.notify.clone();
            drop(pool);
            if let Some(notify) = notify { notify.publish(super::pipeline::Event::Png); }
        }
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
    pub fn bgra(&self) -> &[u8] {
        &self.bytes.bytes
    }

    pub fn bgra_mut(&mut self) -> &mut [u8] {
        &mut self.bytes.bytes
    }
}

pub(super) struct Ticket {
    pub category: Option<Category>,
    result: Option<Receiver<Result<Pixels, Rejected>>>,
}

impl Ticket {
    pub fn try_result(&mut self) -> Option<Result<Pixels, Rejected>> {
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
    result: SyncSender<Result<Pixels, Rejected>>,
    budget: Reservation,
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

struct Pending {
    device: ID3D11Device,
    completion: Option<super::gpu_completion::Ticket>,
    submitted: Instant,
    work: Option<Work>,
    expired: bool,
    metadata: FrameMetadata,
    row_bytes: usize,
    cpu_bytes: Option<Bytes>,
    buffer: Option<CpuBuffer>,
}

pub(super) struct Readbacks {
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
        Self { budget, pending: None, completion: None,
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
        let work = Work { request, result: reply, budget };
        let category = self.submit_frame(work, device, images, frame, selected)?;
        Ok(Some(Ok(Ticket { result: Some(result), category })))
    }

    fn submit_frame(
        &mut self, work: Work, _device: &ID3D11Device, images: &NativeImages, frame: &NativeFrame, selected: bool,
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
        let buffer = images.cpu.take(selected, frame.metadata.retained_source()).ok_or_else(|| super::unavailable("The reserved still CPU buffer is unavailable"))?;
        let category = buffer.category.clone();
        let prepared = self.completion.as_ref().map(|owner| owner.prepare(_device, super::gpu_completion::Kind::Still)).transpose()?.flatten();
        if self.completion.is_some() && prepared.is_none() { return Err(super::unavailable("The still completion slot is occupied")); }
        let submitted = Instant::now();
        frame.copy_into(images.context(), &images.still_staging);
        let completion = prepared.map(|prepared| prepared.submit(images.context())).transpose()?;
        self.pending = Some(Pending { device: _device.clone(), completion, submitted, work: Some(work), expired: false, metadata: frame.metadata.clone(),
            row_bytes, cpu_bytes: Some(cpu_bytes), buffer: Some(buffer) });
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
        let mut offset = 0;
        let map_started = Instant::now();
        let maps = pixels::poll_rows(images.context(), &images.still_staging, pending.row_bytes,
            pending.metadata.extent.height.get() as usize, |row| {
                if !pending.expired {
                    let buffer = pending.buffer.as_mut().expect("a pending readback owns its buffer");
                    buffer.bytes[offset..offset + row.len()].copy_from_slice(row);
                    offset += row.len();
                }
            }, #[cfg(feature = "dev-log")] ["still_map", "still_rows", "still_unmap"]);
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
            let cpu = pending.cpu_bytes.take().expect("a mapped image has a CPU budget");
            let result = if !pending.metadata.covered() {
                #[cfg(feature = "dev-log")]
                log_rejection(&mut self.rejected_log, "completion", Rejected::ApprovalSuppressed);
                Err(Rejected::ApprovalSuppressed)
            } else {
                #[cfg(feature = "dev-log")]
                self.completed_log.note(|| format!("submit_to_ram_us={} map_copy_us={} packed_bytes={} ram_used={}", pending.submitted.elapsed().as_micros(), map_started.elapsed().as_micros(), pending.row_bytes * pending.metadata.extent.height.get() as usize, images.cpu.used()));
                self.budget.completed.fetch_add(1, Ordering::Relaxed);
                self.budget.delay_max_us.fetch_max(u64::try_from(pending.submitted.elapsed().as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
                Ok(Pixels {
                    metadata: pending.metadata.clone(),
                    bytes: pending.buffer.take().expect("a mapped image owns its buffer"), _job: work.budget, _cpu: cpu,
                })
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
        Category::update_all(&[(a.category.clone(), true), (b.category.clone(), false)]);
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
        stale.selected(true);
        assert_eq!(pool.peaks(), (2, 2, 1));
        // Metadata aliases do not return a permit; the actual CPU owner does.
        drop(stale.clone());
        assert_eq!(pool.used(), 2);
        drop((selected, unknown));
        assert_eq!(pool.used(), 0);
        assert_eq!(pool.peaks(), (2, 2, 1));
        let new = pool.take(false, None).unwrap();
        stale.selected(true);
        assert_eq!(pool.0.lock().unwrap().live, vec![(new.category.token, false)]);
        let other = CpuBuffers::new(4).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(other.peaks(), (0, 0, 0));
    }

    #[test]
    fn twenty_raw_buffers_return_only_when_owner_releases_them() {
        let pool = CpuBuffers::new(24).unwrap_or_else(|error| panic!("{error}"));
        let mut held: Vec<_> = (0..BURST_IMAGES).map(|_| pool.take(false, None).unwrap()).collect();
        assert!(!pool.available());
        assert!(pool.take(false, None).is_none());
        drop(held.pop());
        assert!(pool.available());
        let returned = pool.take(false, None).unwrap();
        assert_eq!(returned.bytes.len(), 24);
        assert!(!pool.available());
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
