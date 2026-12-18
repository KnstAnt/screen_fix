use std::{mem::ManuallyDrop, sync::{Arc, Weak}};

use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D11::*,
            Dxgi::Common::{
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
            },
        },
    },
    core::Interface,
};

use super::{ProbeError, encode, pixels, stage, unavailable, video};

pub(super) const HARDWARE_CONVERSIONS: usize = 2;
/// Downstream leases exclude the converter's own output surfaces.
/// Keep the two existing spare inputs independent of the delivery channel.
const VIDEO_INPUTS: usize = video::SELECTION_FRAMES + 2 + encode::MAX_INPUTS;

#[derive(Clone, Copy)]
pub(super) struct VideoFormat {
    pub source: [u32; 2],
    pub content: [u32; 2],
    pub encoded: [u32; 2],
    pub fps: u32,
}

impl VideoFormat {
    pub(super) fn fit(source: [u32; 2], limit: u32, fps: u32) -> Result<Self, ProbeError> {
        let longest = source[0].max(source[1]);
        let limit = limit & !1;
        if source.contains(&0) || limit < 2 || fps == 0 {
            return Err(unavailable("Invalid native video format"));
        }
        let content = if longest <= limit {
            source
        } else {
            source.map(|side| ((u64::from(side) * u64::from(limit) / u64::from(longest)) as u32).max(1))
        };
        let encoded = content.map(|side| (side + 1) & !1);
        Ok(Self { source, content, encoded, fps })
    }

    pub(super) fn bitrate(self) -> u32 {
        let pixels = u64::from(self.encoded[0]) * u64::from(self.encoded[1]);
        if pixels >= 3840 * 2160 {
            20_000_000
        } else if pixels >= 2560 * 1440 {
            12_000_000
        } else {
            8_000_000
        }
    }

    /// The configured mean bitrate: three quarters of the peak.
    pub(super) fn mean_bitrate(self) -> u32 {
        self.bitrate() * 3 / 4
    }
}

/// An encoder's video format, and whether the software encoder takes it.
#[derive(Clone, Copy)]
pub(super) struct Encoding {
    pub format: VideoFormat,
    pub software: bool,
}

pub(super) struct Converter {
    #[cfg(all(test, feature = "dev-log"))]
    pub fixture_nv12_t1: bool,
    #[cfg(all(test, feature = "dev-log"))] pub fixture_packing: Option<pixels::Packing>,
    #[cfg(all(test, feature = "dev-log"))] pub fixture_pack_time: Option<pixels::PackTiming>,
    pub downloads: Option<(super::readback::Downloads, super::pipeline::Notify)>,
    copy: Option<super::readback::PendingCopy>,
    pub completion: Option<std::rc::Rc<super::gpu_completion::Owner>>,
    #[cfg(feature = "dev-log")]
    pub diagnostics: std::rc::Rc<super::video_diagnostics::Timings>,
    device: ID3D11Device,
    video: ID3D11VideoDevice,
    context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext1,
    fence_context: ID3D11DeviceContext4,
    fence: ID3D11Fence,
    next_fence: u64,
    textures: Vec<Arc<ID3D11Texture2D>>,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    format: VideoFormat,
    staging: Option<ID3D11Texture2D>,
    memory: Vec<Weak<encode::nv12::Frame>>,
}

impl Converter {
    pub(super) fn new(device: &ID3D11Device, Encoding { format, software }: Encoding) -> Result<Self, ProbeError> {
        let [width, height] = format.source;
        let [content_width, content_height] = format.content;
        let [encoded_width, encoded_height] = format.encoded;
        let video: ID3D11VideoDevice = stage(device.cast(), "Get the D3D11 video device")?;
        let context = stage(unsafe { device.GetImmediateContext() }, "Get the D3D11 context")?;
        let video_context: ID3D11VideoContext1 =
            stage(context.cast(), "Get the D3D11 conversion context")?;
        let fence_device: ID3D11Device5 = stage(device.cast(), "Get the GPU fence interface")?;
        let fence_context: ID3D11DeviceContext4 = stage(context.cast(), "Get the GPU fence context")?;
        let mut fence: Option<ID3D11Fence> = None;
        stage(
            unsafe { fence_device.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence) },
            "Create the GPU fence",
        )?;
        let fence = fence.ok_or_else(|| unavailable("D3D11 did not return a GPU fence"))?;

        let rate = DXGI_RATIONAL { Numerator: format.fps, Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: encoded_width,
            OutputHeight: encoded_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = stage(
            unsafe { video.CreateVideoProcessorEnumerator(&content) },
            "Check D3D11 video processor support",
        )?;
        let processor = stage(
            unsafe { video.CreateVideoProcessor(&enumerator, 0) },
            "Create the D3D11 video processor",
        )?;
        let source_rect = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        let dest_rect = RECT { left: 0, top: 0, right: content_width as i32, bottom: content_height as i32 };
        let target_rect = RECT { left: 0, top: 0, right: encoded_width as i32, bottom: encoded_height as i32 };
        let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 {
            RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
        }};
        // The processor belongs to this recording and its geometry is fixed.
        unsafe {
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            video_context.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target_rect));
            video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest_rect));
        }
        let staging = if software {
            Some(pixels::texture(device, encoded_width, encoded_height, DXGI_FORMAT_NV12, 0, true)?)
        } else {
            None
        };
        Ok(Self {
            #[cfg(all(test, feature = "dev-log"))]
            fixture_nv12_t1: false,
            #[cfg(all(test, feature = "dev-log"))] fixture_packing: Default::default(),
            #[cfg(all(test, feature = "dev-log"))] fixture_pack_time: None,
            downloads: None, copy: None, completion: None,
            #[cfg(feature = "dev-log")]
            diagnostics: super::video_diagnostics::Timings::new("video_gpu_timing"),
            device: device.clone(), video, context, video_context, fence_context, fence, next_fence: 0, textures: Vec::new(),
            enumerator, processor, format, staging, memory: Vec::new(),
        })
    }

    pub(super) fn conversion_limit(&self) -> usize {
        if self.staging.is_some() { 1 } else { HARDWARE_CONVERSIONS }
    }

    pub(super) fn submit(
        &mut self,
        source: &ID3D11Texture2D,
        width: i32,
        height: i32,
    ) -> Result<Option<PendingSample>, ProbeError> {
        #[cfg(feature = "dev-log")]
        let _submit = self.diagnostics.span(super::video_diagnostics::Stage::SubmitCall);
        if [width as u32, height as u32] != self.format.source {
            return Err(unavailable("The WGC frame size changed during recording"));
        }
        if !self.release_discarded_copy()? { return Ok(None); }
        self.memory.retain(|entry| entry.strong_count() != 0);
        if self.memory.len() >= VIDEO_INPUTS + 1 {
            #[cfg(feature = "dev-log")]
            self.diagnostics.record(super::video_diagnostics::Stage::SoftwareInputLimit, std::time::Duration::ZERO);
            return Ok(None);
        }
        let fence_value = self.next_fence.checked_add(1)
            .filter(|value| *value < u64::MAX)
            .ok_or_else(|| unavailable("The GPU fence counter overflowed"))?;
        let texture = {
            #[cfg(feature = "dev-log")]
            let _span = self.diagnostics.span(super::video_diagnostics::Stage::AcquireOutput);
            self.acquire_texture()?
        };
        let Some(texture) = texture else {
            #[cfg(feature = "dev-log")]
            self.diagnostics.record(super::video_diagnostics::Stage::Nv12TextureLimit, std::time::Duration::ZERO);
            return Ok(None);
        };
        let prepared = if let Some(owner) = &self.completion {
            let Some(prepared) = owner.prepare_conversion(&self.fence, fence_value, &texture)? else { return Ok(None) };
            Some(prepared)
        } else { None };
        self.next_fence = fence_value;
        #[cfg(feature = "dev-log")]
        let views_start = std::time::Instant::now();

        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut input_view = None;
        stage(
            unsafe { self.video.CreateVideoProcessorInputView(source, &self.enumerator, &input_desc, Some(&mut input_view)) },
            "Prepare the BGRA input for the video processor",
        )?;
        let mut output_view = None;
        stage(
            unsafe { self.video.CreateVideoProcessorOutputView(texture.as_ref(), &self.enumerator, &output_desc, Some(&mut output_view)) },
            "Prepare the NV12 output for the video processor",
        )?;
        let output_view = output_view.ok_or_else(|| unavailable("The video processor did not return an NV12 output view"))?;
        let input_view = input_view.ok_or_else(|| unavailable("The video processor did not return a BGRA input view"))?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        #[cfg(feature = "dev-log")]
        self.diagnostics.record(super::video_diagnostics::Stage::CreateViews, views_start.elapsed());
        // Both views were created above on this device, and `stream` owns the
        // input view, which is released once after the call. The caller keeps
        // `source` alive across the call; the GPU orders later writes to it
        // behind this blit on the same immediate context.
        #[cfg(feature = "dev-log")]
        let blit_start = std::time::Instant::now();
        let blit = unsafe {
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(&self.context, "video_bgra_nv12");
            let result = self.video_context.VideoProcessorBlt(&self.processor, &output_view, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result
        };
        #[cfg(feature = "dev-log")]
        self.diagnostics.record(super::video_diagnostics::Stage::BlitCall, blit_start.elapsed());
        stage(blit, "Convert BGRA to NV12 on the GPU")?;
        #[cfg(feature = "dev-log")]
        let signal_start = std::time::Instant::now();
        if let Some(staging) = &self.staging {
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(&self.context, "video_nv12_copy");
            unsafe { self.context.CopyResource(staging, texture.as_ref()) };
        }
        if prepared.is_none() {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("video_signal");
            stage(unsafe { self.fence_context.Signal(&self.fence, fence_value) }, "Signal GPU video conversion completion")?;
        }
        if prepared.is_none() {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("video_flush");
            unsafe { self.context.Flush() };
        }
        #[cfg(feature = "dev-log")]
        let timing = super::video_diagnostics::SampleTiming::new();
        let completion = prepared.map(|prepared| prepared.submit(&self.context)).transpose()?;
        #[cfg(feature = "dev-log")]
        self.diagnostics.record(super::video_diagnostics::Stage::SignalFlush, signal_start.elapsed());
        Ok(Some(PendingSample { texture, fence_value, completion: std::cell::RefCell::new(completion),
            #[cfg(feature = "dev-log")]
            timing,
        }))
    }

    #[cfg(test)]
    pub(super) fn fixture_copy_pending(&self) -> bool { self.copy.is_some() }

    /// Called only after the previous observation has been discarded or delivered.
    pub fn release_discarded_copy(&mut self) -> Result<bool, ProbeError> {
        if let Some(copy) = &mut self.copy {
            let Some(result) = copy.poll()? else { return Ok(false) };
            self.copy = None;
            if matches!(result, Err(super::readback::Rejected::CaptureFailed)) {
                return Err(unavailable("The NV12 download failed"));
            }
        }
        Ok(true)
    }

    pub fn ready(&self, sample: &PendingSample) -> Result<bool, ProbeError> {
        if let Some(owner) = &self.completion { owner.service()?; }
        Ok(self.fence_ready(sample)? && sample.completion.borrow().as_ref().is_none_or(super::gpu_completion::Ticket::ready))
    }

    /// The diagnostic conversion probe reads the fence without servicing or
    /// releasing completion slots. Only ready() decides access to the sample.
    pub(super) fn fence_ready(&self, sample: &PendingSample) -> Result<bool, ProbeError> {
        let value = unsafe { self.fence.GetCompletedValue() };
        if value == u64::MAX {
            return Err(unavailable("The GPU device became unavailable after video conversion"));
        }
        let ready = value >= sample.fence_value;
        #[cfg(feature = "dev-log")]
        {
            sample.timing.observe(ready, std::time::Instant::now(), &self.diagnostics);
            self.diagnostics.maybe_flush();
        }
        Ok(ready)
    }

    pub(super) fn input(&mut self, sample: &PendingSample) -> Result<std::task::Poll<Option<encode::Input>>, ProbeError> {
        use std::task::Poll::{Pending, Ready};
        let Some(staging) = &self.staging else {
            return Ok(Ready(Some(encode::Input::Texture(Arc::clone(&sample.texture)))));
        };
        let [width, height] = self.format.encoded.map(|side| side as usize);
        let rows = height + height / 2;
        if let Some(copy) = &mut self.copy {
            let Some(result) = copy.poll().transpose() else { return Ok(Pending) };
            // A disconnected CPU reply also consumes the copy.
            let mut completed = self.copy.take().unwrap();
            match result? {
                Ok(super::readback::Copied::Native(written)) => {
                    // This reply retires the only writer to completed's lock.
                    let frame = unsafe { completed.finish(written, #[cfg(feature = "dev-log")] sample.timing.ready_at())? };
                    return Ok(Ready(Some(self.memory_input(frame))));
                }
                #[cfg(all(test, feature = "dev-log"))]
                Ok(super::readback::Copied::Comparison(packed)) => {
                    self.fixture_pack_time = Some(packed.timing);
                    return Ok(Ready(Some(encode::Input::Memory(packed.bytes))));
                }
                Err(super::readback::Rejected::Pressure) => return Ok(Ready(None)),
                Err(_) => return Err(unavailable("The NV12 download failed")),
            }
        }
        let map = || pixels::map_rows(&self.context, staging, width, rows,
            #[cfg(feature = "dev-log")] ["video_map", "video_rows", "video_unmap"]);
        let notified = sample.ticket_ready() == Some(true);
        #[cfg(all(test, feature = "dev-log"))]
        let notified = notified && !self.fixture_nv12_t1;
        let result = pixels::map_after_completion(notified, map);
        let Some((guard, mapped)) = result? else {
            if let Some(owner) = &self.completion {
                let prepared = owner.prepare(&self.device, super::gpu_completion::Kind::Conversion)?
                    .ok_or_else(|| unavailable("The conversion completion slot is occupied"))?;
                *sample.completion.borrow_mut() = Some(prepared.submit(&self.context)?);
            }
            return Ok(Pending);
        };
        if let Some((downloads, notify)) = &self.downloads {
            self.copy = Some(super::readback::download_video(downloads, notify, guard, mapped,
                #[cfg(all(test, feature = "dev-log"))] self.fixture_packing)?);
            return Ok(Pending);
        }
        #[cfg(all(test, feature = "dev-log"))]
        if let Some(mode) = self.fixture_packing {
            let packed = unsafe { mapped.pack_video(Some(guard), mode) };
            self.fixture_pack_time = Some(packed.timing);
            return Ok(Ready(Some(encode::Input::Memory(packed.bytes))));
        }
        let (lock, target) = encode::nv12::Locked::allocate(&mapped)?;
        // Both guards stay on this thread throughout the local copy.
        let written = unsafe { target.copy(mapped) };
        drop(guard);
        let frame = unsafe { lock.finish(written, #[cfg(feature = "dev-log")] sample.timing.ready_at())? };
        Ok(Ready(Some(self.memory_input(frame))))
    }

    fn memory_input(&mut self, frame: Arc<encode::nv12::Frame>) -> encode::Input {
        self.memory.push(Arc::downgrade(&frame));
        encode::Input::Nv12(frame)
    }

    fn acquire_texture(&mut self) -> Result<Option<Arc<ID3D11Texture2D>>, ProbeError> {
        if let Some(texture) = self.textures.iter().find(|texture| Arc::strong_count(texture) == 1) {
            return Ok(Some(Arc::clone(texture)));
        }
        if self.textures.len() >= VIDEO_INPUTS + self.conversion_limit() {
            return Ok(None);
        }
        let texture = Arc::new(create_nv12_texture(&self.device, self.format.encoded, self.staging.is_none())?);
        self.textures.push(Arc::clone(&texture));
        Ok(Some(texture))
    }
}

pub(super) struct PendingSample {
    completion: std::cell::RefCell<Option<super::gpu_completion::Ticket>>,
    #[cfg(feature = "dev-log")]
    pub timing: super::video_diagnostics::SampleTiming,
    texture: Arc<ID3D11Texture2D>,
    fence_value: u64,
}

impl PendingSample {
    // Read only what the completion owner has already serviced.
    pub(super) fn ticket_ready(&self) -> Option<bool> {
        self.completion.borrow().as_ref().map(super::gpu_completion::Ticket::ready)
    }
}

fn create_nv12_texture(device: &ID3D11Device, [width, height]: [u32; 2], shared: bool) -> Result<ID3D11Texture2D, ProbeError> {
    let texture_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        MiscFlags: if shared { D3D11_RESOURCE_MISC_SHARED.0 as u32 } else { 0 },
        ..Default::default()
    };
    let mut texture = None;
    stage(
        unsafe { device.CreateTexture2D(&texture_desc, None, Some(&mut texture)) },
        "Create an NV12 texture",
    )?;
    texture.ok_or_else(|| unavailable("D3D11 did not return an NV12 texture"))
}
