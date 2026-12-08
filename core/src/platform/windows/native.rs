use std::{cell::RefCell, collections::VecDeque, rc::{Rc, Weak}, sync::Arc};

use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
};

use crate::{capture::frame::{FrameExtent, FrameMetadata}, protocol::FrameId};

use super::{ProbeError, hdr::ToneMap, pixels::Painter, readback::{Budget, Bytes, GPU_IMAGES, CpuBuffers, image_bytes}, stage, unavailable};

const HISTORY: usize = GPU_IMAGES;
// Metadata only: holes remain selectable so a lost frame is never substituted.
const RECORDS: usize = 256;

#[derive(Clone)]
pub(super) struct NativeFrame {
    pub metadata: FrameMetadata,
    pub change: Option<f64>,
    pub change_sampled: bool,
    texture: Rc<RefCell<Option<Arc<ID3D11Texture2D>>>>,
    #[cfg(feature = "dev-log")]
    release_reason: Rc<RefCell<Option<String>>>,
}

impl NativeFrame {
    pub fn native_pending(&self) -> bool { self.texture.borrow().is_some() }

    /// All still aliases relinquish the source together, after CopyResource.
    /// Real video consumers keep their Arc and still prevent pool reuse.
    pub fn release_native(&self) { self.texture.borrow_mut().take(); }

    #[cfg(feature = "dev-log")]
    pub fn note_release(&self, reason: String) {
        // Preserve the cause of the first relinquishment of the shared native reference across aliases.
        if self.native_pending() && self.release_reason.borrow().is_none() {
            *self.release_reason.borrow_mut() = Some(reason);
        }
    }

    pub fn copy_into(&self, context: &ID3D11DeviceContext, staging: &ID3D11Texture2D) {
        // Staging owns this copy. Later reuse of native history is ordered behind it.
        {
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(context, "still_raw_copy");
            unsafe { context.CopyResource(staging, self.texture.borrow().as_ref().expect("native source owns a texture").as_ref()); }
        }
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new("still_raw_flush");
        unsafe { context.Flush(); }
    }
}

pub(super) struct NativeImages {
    #[cfg(feature = "dev-log")]
    retired_log: crate::devlog::RunLog,
    #[cfg(feature = "dev-log")]
    compact_log: crate::devlog::RunLog,
    #[cfg(feature = "dev-log")]
    pub metadata_compactions: u64,
    pub cpu: CpuBuffers,
    pub still_staging: ID3D11Texture2D,
    _staging_bytes: Bytes,
    context: ID3D11DeviceContext,
    extent: FrameExtent,
    allocation_bytes: u64,
    pool: Vec<Arc<ID3D11Texture2D>>,
    history: VecDeque<NativeFrame>,
    staged: VecDeque<(Arc<ID3D11Texture2D>, FrameMetadata)>,
    evicted: Option<FrameMetadata>,
    retained: RefCell<VecDeque<Rc<HeldFrame>>>,
}

impl NativeImages {
    #[cfg(test)]
    pub fn fixture_released(&self) -> Box<dyn Fn() -> bool> {
        let weak: Vec<_> = self.pool.iter().map(Arc::downgrade).collect();
        let cpu = self.cpu.fixture_released();
        Box::new(move || cpu() && weak.iter().all(|texture| texture.upgrade().is_none()))
    }

    pub fn new(device: &ID3D11Device, extent: FrameExtent, budget: &Arc<Budget>) -> Result<Self, ProbeError> {
        let frame_bytes = image_bytes(extent).ok_or_else(|| unavailable("The native frame extent overflows retention"))?;
        budget.prepare(extent)?;
        let cpu = CpuBuffers::new(frame_bytes)?;
        let still_staging = super::pixels::texture(device, extent.width.get(), extent.height.get(),
            DXGI_FORMAT_B8G8R8A8_UNORM, 0, true)?;
        let staging_bytes = budget.reserve(frame_bytes).map_err(|_| unavailable("Reserve still staging bytes"))?;
        let slots = HISTORY;
        let allocation_bytes = (frame_bytes as u64).checked_mul(slots as u64)
            .ok_or_else(|| unavailable("The native frame extent overflows the retention calculation"))?;
        let mut pool = Vec::with_capacity(slots);
        for _ in 0..slots {
            let texture = super::pixels::texture(
                device, extent.width.get(), extent.height.get(), DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32, false,
            )?;
            pool.push(Arc::new(texture));
        }
        let context = stage(unsafe { device.GetImmediateContext() }, "Get the native capture GPU context")?;
        crate::devlog::devlog!("still_buffer", "configured width={} height={} gpu_slots={} ram_slots={} staging_slots=1 native_bytes={} ram_bytes={}",
            extent.width, extent.height, HISTORY, super::readback::CPU_IMAGES, allocation_bytes,
            frame_bytes as u64 * super::readback::CPU_IMAGES as u64);
        Ok(Self {
            #[cfg(feature = "dev-log")] retired_log: crate::devlog::RunLog::new("still_buffer", "proven_irrelevant_release"),
            #[cfg(feature = "dev-log")] compact_log: crate::devlog::RunLog::new("still_history", "metadata_compacted"),
            #[cfg(feature = "dev-log")] metadata_compactions: 0,
            cpu, still_staging, _staging_bytes: staging_bytes, context, extent, allocation_bytes, pool, history: VecDeque::with_capacity(HISTORY), staged: VecDeque::with_capacity(HISTORY), evicted: None, retained: RefCell::new(VecDeque::new()) })
    }

    pub fn cpu_allocation_bytes(&self) -> u64 {
        image_bytes(self.extent).unwrap_or(0) as u64 * super::readback::CPU_IMAGES as u64
    }

    pub fn allocation_bytes(&self) -> u64 {
        self.allocation_bytes
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn copy(&self, source: &ID3D11Texture2D, tone_map: Option<&ToneMap>) -> Result<Option<Arc<ID3D11Texture2D>>, ProbeError> {
        let Some(texture) = self.pool.iter().find(|texture| Arc::strong_count(texture) == 1) else {
            return Ok(None);
        };
        let region = D3D11_BOX {
            right: self.extent.width.get(), bottom: self.extent.height.get(), back: 1,
            ..Default::default()
        };
        // The source rectangle was checked against the WGC texture bounds. The copy is
        // ordered on the capture context before the frame lease is returned to WGC.
        let destination = tone_map.map_or(texture.as_ref(), |tone_map| &tone_map.scratch);
        {
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(&self.context, "native_copy");
            unsafe { self.context.CopySubresourceRegion(destination, 0, 0, 0, 0, source, 0, Some(&region)); }
        }
        {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("native_flush");
            unsafe { self.context.Flush(); }
        }
        Ok(Some(Arc::clone(texture)))
    }

    pub fn finish_copy(&self, texture: &ID3D11Texture2D, painter: &Painter, tone_map: Option<&ToneMap>) -> Result<(), ProbeError> {
        if let Some(tone_map) = tone_map {
            tone_map.convert(painter, &self.context, texture, self.extent)?;
        }
        Ok(())
    }

    pub fn free_destinations(&self) -> usize {
        self.pool.iter().filter(|texture| Arc::strong_count(texture) == 1).count()
    }

    pub fn oldest_native(&self) -> Option<&NativeFrame> {
        self.history.iter().find(|frame| frame.native_pending())
    }

    pub fn keep(&self, frame: Rc<HeldFrame>) {
        if self.find(frame.metadata.id).is_some()
            && !self.retained.borrow().iter().any(|old| old.metadata.id == frame.metadata.id) {
            self.retained.borrow_mut().push_back(frame);
        }
    }

    /// Reclaim only history ownership; live selected/private consumers survive.
    /// Keep a predecessor for each interval at the certified lookback boundary.
    pub fn retire_before(&mut self, before: crate::protocol::SessionTimeUs, holds: &Holds) {
        let irrelevant = |meta: &FrameMetadata| {
            let interval = super::still_time::Interval {
                geometry: meta.geometry.id, capture: meta.id.epoch, admission: meta.admission,
                approval: meta.approval_generation, elevated_visit: meta.elevated_visit(),
            };
            self.history.iter().any(|next| next.metadata.id.sequence.0 > meta.id.sequence.0
                && next.metadata.source_t_us < before && interval.contains(&next.metadata))
        };
        self.retained.borrow_mut().retain(|held| !irrelevant(&held.metadata));
        for frame in &self.history {
            if frame.native_pending() && !holds.holds(frame.metadata.id) && irrelevant(&frame.metadata) {
                #[cfg(feature = "dev-log")]
                self.retired_log.note(|| "certified_progress_and_predecessor checked; no readback".to_owned());
                #[cfg(feature = "dev-log")]
                frame.note_release("certified_predecessor_retirement".to_owned());
                frame.release_native();
            }
        }
    }

    // Uncertified elevated frames use the same four textures, never a spare pool.
    pub fn staging_full(&self) -> bool { self.staged.len() == HISTORY }

    pub fn stage(&mut self, texture: Arc<ID3D11Texture2D>, metadata: FrameMetadata) {
        debug_assert!(!self.staging_full());
        self.staged.push_back((texture, metadata));
    }

    pub fn staged(&self) -> Option<FrameMetadata> {
        self.staged.front().map(|(_, metadata)| metadata.clone())
    }

    pub fn take_staged(&mut self) -> Option<(Arc<ID3D11Texture2D>, FrameMetadata)> {
        self.staged.pop_front()
    }

    pub fn clear_staged(&mut self) { self.staged.clear(); }

    pub fn remember(&mut self, texture: Arc<ID3D11Texture2D>, metadata: FrameMetadata) {
        if self.history.len() == RECORDS {
            if let Some(old) = self.history.pop_front() {
                #[cfg(feature = "dev-log")]
                {
                    self.metadata_compactions = self.metadata_compactions.saturating_add(1);
                    self.compact_log.note(|| format!("records_limit={RECORDS}"));
                }
                self.retained.borrow_mut().retain(|held| held.metadata.id != old.metadata.id);
                self.evicted = Some(old.metadata);
            }
        }
        self.history.push_back(NativeFrame { #[cfg(feature = "dev-log")] release_reason: Rc::new(RefCell::new(None)), texture: Rc::new(RefCell::new(Some(texture))), metadata, change: None, change_sampled: false });
    }

    pub fn flush_diagnostics(&mut self) {
        #[cfg(feature = "dev-log")]
        { self.retired_log.summarize(); self.compact_log.summarize(); }
    }

    pub fn clear_history(&mut self) {
        self.flush_diagnostics();
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("still_history", "action=clear records={} retained_owners={} staged={} prior_eviction={}",
            self.history.len(), self.retained.borrow().len(), self.staged.len(), self.evicted.is_some());
        self.history.clear();
        self.retained.borrow_mut().clear();
        self.clear_staged();
        self.evicted = None;
        #[cfg(feature = "dev-log")]
        { self.metadata_compactions = 0; }
    }

    pub fn history(&self) -> &VecDeque<NativeFrame> {
        &self.history
    }

    pub fn last_evicted(&self) -> Option<FrameMetadata> {
        self.evicted.clone()
    }

    pub fn lease(&self, id: FrameId) -> Option<NativeFrame> {
        self.find(id).cloned()
    }

    fn find(&self, id: FrameId) -> Option<&NativeFrame> {
        self.history.iter().find(|frame| frame.metadata.id == id)
    }

    pub fn record_change(&mut self, id: FrameId, change: Option<f64>) {
        if let Some(frame) = self.history.iter_mut().find(|frame| frame.metadata.id == id) {
            frame.change = change;
            frame.change_sampled = true;
        }
    }

    pub fn change(&self, id: FrameId) -> Option<f64> {
        self.find(id).and_then(|frame| frame.change)
    }
}

/// Shared physical work survives private approval, public attachment and quiet
/// tracking. Only metadata remains here once its GPU lease transfers to RAM.
pub(super) struct HeldFrame {
    pub metadata: FrameMetadata,
    pub work: RefCell<super::stills::FrameWork>,
}

pub(super) struct Holds {
    live: Vec<(FrameId, Weak<HeldFrame>)>,
    budget: Arc<Budget>,
}

impl Holds {
    pub fn new(budget: Arc<Budget>) -> Self {
        Self { live: Vec::with_capacity(RECORDS), budget }
    }

    pub fn frames(&self) -> impl Iterator<Item = Rc<HeldFrame>> + '_ {
        self.live.iter().filter_map(|(_, frame)| frame.upgrade())
    }

    pub fn retain(&mut self, frame: &NativeFrame, priority: super::still_png::Priority) -> Option<Rc<HeldFrame>> {
        self.live.retain(|(_, frame)| frame.strong_count() != 0);
        if let Some(held) = self.live.iter().find_map(|(id, held)| {
            (*id == frame.metadata.id).then(|| held.upgrade()).flatten()
        }) {
            held.work.borrow_mut().raise_priority(priority);
            return Some(held);
        }
        if !frame.native_pending() {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("still_retention", "result=payload_unavailable live_owner=false native=false release_reason={:?}", frame.release_reason.borrow().as_deref());
            return None;
        }
        let Some(size) = image_bytes(frame.metadata.extent) else {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("still_retention", "result=invalid_extent native=true");
            return None;
        };
        let bytes = match self.budget.reserve(size) {
            Ok(bytes) => bytes,
            Err(_) => {
                #[cfg(feature = "dev-log")]
                crate::devlog::devlog!("still_retention", "result=budget_refused native=true requested_bytes={}", size);
                return None;
            }
        };
        let held = Rc::new(HeldFrame { metadata: frame.metadata.clone(),
            work: RefCell::new(super::stills::FrameWork::retained(frame.clone(), bytes, priority)) });
        self.live.push((frame.metadata.id, Rc::downgrade(&held)));
        Some(held)
    }

    #[cfg(test)]
    pub fn register_fixture(&mut self, frame: &Rc<HeldFrame>) {
        self.live.push((frame.metadata.id, Rc::downgrade(frame)));
    }

    pub fn holds(&self, id: FrameId) -> bool {
        self.live.iter().any(|(held, frame)| *held == id && frame.strong_count() != 0)
    }
}
