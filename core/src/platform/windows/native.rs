use std::{collections::VecDeque, sync::Arc};

use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
};

use crate::capture::frame::{FrameExtent, FrameMetadata};

use super::{ProbeError, hdr::ToneMap, pixels::Painter, readback::{Budget, GPU_IMAGES, CpuBuffers, image_bytes}, stage, unavailable};

const HISTORY: usize = GPU_IMAGES;
// Metadata only: holes remain selectable so a lost frame is never substituted.
pub(super) const RECORDS: usize = 256;

pub(super) struct NativeFrame {
    pub metadata: Arc<FrameMetadata>,
    pub change: Option<f64>,
    pub sampled_revision: Option<u64>,
}

impl NativeFrame {
    pub fn record(metadata: Arc<FrameMetadata>) -> Self {
        Self { metadata, change: None, sampled_revision: None }
    }

}

/// Capture records used by still selection. The last evicted record marks an
/// unknown prefix; losing its pixels alone does not remove a record.
#[derive(Default)]
pub(super) struct FrameHistory {
    pub records: VecDeque<NativeFrame>,
    pub last_evicted: Option<FrameMetadata>,
    pub change_revision: u64,
    #[cfg(feature = "dev-log")]
    pub metadata_compactions: u64,
}

pub(super) struct NativeImages {
    pub cpu: CpuBuffers,
    pub still_staging: ID3D11Texture2D,
    context: ID3D11DeviceContext,
    extent: FrameExtent,
    allocation_bytes: u64,
    pool: Vec<Arc<ID3D11Texture2D>>,
    history: VecDeque<(Arc<FrameMetadata>, Arc<ID3D11Texture2D>)>,
}

impl NativeImages {
    #[cfg(test)]
    pub fn fixture_released(&self) -> Box<dyn Fn() -> bool> {
        let weak: Vec<_> = self.pool.iter().map(Arc::downgrade).collect();
        let cpu = self.cpu.fixture_released();
        Box::new(move || cpu() && weak.iter().all(|texture| texture.upgrade().is_none()))
    }

    pub fn new(device: &ID3D11Device, extent: FrameExtent, budget: &std::rc::Rc<Budget>) -> Result<Self, ProbeError> {
        let frame_bytes = image_bytes(extent).ok_or_else(|| unavailable("The native frame extent overflows retention"))?;
        budget.prepare(extent)?;
        let cpu = CpuBuffers::new(frame_bytes)?;
        let still_staging = super::pixels::texture(device, extent.width.get(), extent.height.get(),
            DXGI_FORMAT_B8G8R8A8_UNORM, 0, true)?;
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
            cpu, still_staging, context, extent, allocation_bytes, pool, history: VecDeque::with_capacity(HISTORY) })
    }

    #[cfg(any(test, feature = "dev-log"))]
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

    pub fn oldest_native(&self) -> Option<&FrameMetadata> {
        self.history.front().map(|(metadata, _)| metadata.as_ref())
    }

    pub fn remember(&mut self, texture: Arc<ID3D11Texture2D>, metadata: Arc<FrameMetadata>) {
        self.history.push_back((metadata, texture));
    }

    pub fn release_oldest(&mut self) {
        self.history.pop_front();
    }

    pub fn stage_oldest(&mut self, standalone: bool) -> Arc<FrameMetadata> {
        let (metadata, texture) = self.history.pop_front().expect("oldest native source");
        {
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(&self.context, "still_raw_copy");
            unsafe { self.context.CopyResource(&self.still_staging, texture.as_ref()); }
        }
        if standalone {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("still_raw_flush");
            unsafe { self.context.Flush(); }
        }
        metadata
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}
