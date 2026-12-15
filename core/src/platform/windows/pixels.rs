use std::collections::VecDeque;

use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::D3DCompile, ID3DBlob, ID3DInclude},
        Direct3D11::*,
        Dxgi::{DXGI_ERROR_WAS_STILL_DRAWING, Common::{DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC}},
    },
    core::{PCSTR, s},
};

use crate::{capture::frame::FrameMetadata, protocol::FrameId};
use std::sync::Arc;

use super::{ProbeError, stage, unavailable};

const THUMB_WIDTH: u32 = 256;
const THUMB_HEIGHT: u32 = 144;
const THUMB_SLOTS: usize = 3;

const COVER: &str = r#"
float4 cover(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv.x * 2 - 1, 1 - uv.y * 2, 0, 1);
}
"#;

/// The thumbnail luma shader; `luma_shader` defines its target size.
const LUMA: &str = r#"
Texture2D<float4> source_pixels : register(t0);
float luma(float4 position : SV_Position) : SV_Target {
    uint2 source_size;
    source_pixels.GetDimensions(source_size.x, source_size.y);
    uint2 cell = uint2(position.xy);
    uint2 target_size = uint2(THUMB_WIDTH, THUMB_HEIGHT);
    uint2 begin = cell * source_size / target_size;
    uint2 end = max(begin + 1, (cell + 1) * source_size / target_size);
    float sum = 0;
    for (uint y = begin.y; y < end.y; ++y) {
        for (uint x = begin.x; x < end.x; ++x) {
            sum += dot(source_pixels.Load(int3(x, y, 0)).rgb, float3(0.2126, 0.7152, 0.0722));
        }
    }
    uint2 extent = end - begin;
    return sum / (extent.x * extent.y);
}
"#;

pub(super) struct Painter {
    device: ID3D11Device,
    deferred: ID3D11DeviceContext,
    cover: ID3D11VertexShader,
}

impl Painter {
    pub fn new(device: &ID3D11Device) -> Result<Self, ProbeError> {
        let mut deferred = None;
        stage(unsafe { device.CreateDeferredContext(0, Some(&mut deferred)) }, "Create the capture shader context")?;
        let deferred = deferred.ok_or_else(|| unavailable("D3D11 did not return the capture shader context"))?;
        let bytecode = compile(COVER, s!("cover"), s!("vs_5_0"))?;
        let mut cover = None;
        stage(unsafe { device.CreateVertexShader(blob(&bytecode), None::<&ID3D11ClassLinkage>, Some(&mut cover)) },
            "Create the full-screen capture vertex shader")?;
        let cover = cover.ok_or_else(|| unavailable("D3D11 did not return the capture vertex shader"))?;
        Ok(Self { device: device.clone(), deferred, cover })
    }

    pub fn pixel(&self, source: &str, entry: PCSTR) -> Result<ID3D11PixelShader, ProbeError> {
        let bytecode = compile(source, entry, s!("ps_5_0"))?;
        let mut shader = None;
        stage(unsafe { self.device.CreatePixelShader(blob(&bytecode), None::<&ID3D11ClassLinkage>, Some(&mut shader)) },
            "Create the capture pixel shader")?;
        shader.ok_or_else(|| unavailable("D3D11 did not return the capture pixel shader"))
    }

    pub fn draw(
        &self, immediate: &ID3D11DeviceContext, shader: &ID3D11PixelShader,
        source: &ID3D11Texture2D, target: &ID3D11Texture2D, width: u32, height: u32,
        constants: Option<&ID3D11Buffer>,
        #[cfg(feature = "dev-log")] diagnostic_stage: &'static str,
    ) -> Result<(), ProbeError> {
        #[cfg(feature = "dev-log")]
        let preparation = super::gpu_diagnostics::Cpu::new(if diagnostic_stage == "hdr_draw" { "hdr_prepare" } else { "thumbnail_prepare" });
        let mut input = None;
        stage(unsafe { self.device.CreateShaderResourceView(source, None, Some(&mut input)) },
            "Create the capture shader input view")?;
        let mut output = None;
        stage(unsafe { self.device.CreateRenderTargetView(target, None, Some(&mut output)) },
            "Create the capture shader output view")?;
        if input.is_none() || output.is_none() {
            return Err(unavailable("D3D11 did not return a capture shader view"));
        }
        let viewport = D3D11_VIEWPORT {
            Width: width as f32, Height: height as f32, MaxDepth: 1.0, ..Default::default()
        };
        let mut commands = None;
        // Record graphics state locally, then restore the shared immediate context
        // after submitting this command list. All GPU operations originate on capture.
        unsafe {
            self.deferred.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.deferred.VSSetShader(&self.cover, None);
            self.deferred.PSSetShader(shader, None);
            self.deferred.PSSetConstantBuffers(0, Some(&[constants.cloned()]));
            self.deferred.PSSetShaderResources(0, Some(&[input]));
            self.deferred.RSSetViewports(Some(&[viewport]));
            self.deferred.OMSetRenderTargets(Some(&[output]), None::<&ID3D11DepthStencilView>);
            self.deferred.Draw(3, 0);
            stage(self.deferred.FinishCommandList(false, Some(&mut commands)), "Finish capture shader commands")?;
            let commands = commands.ok_or_else(|| unavailable("D3D11 did not return capture shader commands"))?;
            #[cfg(feature = "dev-log")]
            drop(preparation);
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(immediate, diagnostic_stage);
            immediate.ExecuteCommandList(&commands, true);
        }
        Ok(())
    }
}

fn compile(source: &str, entry: PCSTR, profile: PCSTR) -> Result<ID3DBlob, ProbeError> {
    let mut code = None;
    stage(unsafe {
        D3DCompile(source.as_ptr().cast(), source.len(), PCSTR::null(), None, None::<&ID3DInclude>,
            entry, profile, 0, 0, &mut code, None)
    }, "Compile the built-in capture GPU shader")?;
    code.ok_or_else(|| unavailable("D3D11 did not return capture shader bytecode"))
}

fn blob(code: &ID3DBlob) -> &[u8] {
    // The shader consumes this slice during creation while the compiler blob is alive.
    unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize()) }
}

pub(super) fn texture(
    device: &ID3D11Device, width: u32, height: u32, format: DXGI_FORMAT, bind: u32, staging: bool,
) -> Result<ID3D11Texture2D, ProbeError> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width, Height: height, MipLevels: 1, ArraySize: 1, Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
        BindFlags: bind,
        CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
        ..Default::default()
    };
    let mut result = None;
    stage(unsafe { device.CreateTexture2D(&description, None, Some(&mut result)) }, "Allocate a capture GPU texture")?;
    result.ok_or_else(|| unavailable("D3D11 did not return a capture GPU texture"))
}

/// Only a busy nonblocking Map yields Ok(None). One extra attempt after a
/// completion signal leaves the caller's existing rearm path and deadline intact.
pub(super) fn map_after_completion<T, E>(notified: bool, mut attempt: impl FnMut() -> Result<Option<T>, E>)
    -> Result<Option<T>, E>
{
    match attempt() {
        Ok(None) if notified => attempt(),
        result => result,
    }
}

#[test]
fn map_retry_is_bounded_and_preserves_errors() {
    let ok = Ok(Some(7u8));
    let busy = Ok(None);
    let error = Err("map failed");
    for (notified, first, second, expected, count) in [
        (true, ok, busy, ok, 1), (true, busy, ok, ok, 2),
        (true, busy, busy, busy, 2), (false, busy, ok, busy, 1),
        (true, error, ok, error, 1), (true, busy, error, error, 2),
    ] {
        let mut calls = 0;
        let result = map_after_completion(notified, || {
            calls += 1;
            [first, second][calls - 1]
        });
        assert_eq!((result, calls), (expected, count));
    }
}

pub(super) fn poll_rows(
    context: &ID3D11DeviceContext, staging: &ID3D11Texture2D,
    row_bytes: usize, height: usize,
    notified: bool, mut row: impl FnMut(&[u8]),
    #[cfg(feature = "dev-log")] diagnostic_stages: [&'static str; 3],
) -> Result<bool, ProbeError> {
    let Some((_guard, rows)) = map_after_completion(notified, || map_rows(context, staging, row_bytes, height,
        #[cfg(feature = "dev-log")] diagnostic_stages))? else { return Ok(false); };
    #[cfg(feature = "dev-log")]
    let _cpu = super::gpu_diagnostics::Cpu::new(diagnostic_stages[1]);
    // The local guard keeps the staging resource mapped throughout the call.
    unsafe { rows.for_each(&mut row); }
    Ok(true)
}

pub(super) fn map_rows(context: &ID3D11DeviceContext, staging: &ID3D11Texture2D,
    row_bytes: usize, height: usize,
    #[cfg(feature = "dev-log")] diagnostic_stages: [&'static str; 3],
) -> Result<Option<(Mapped, Rows)>, ProbeError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let map = {
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new(diagnostic_stages[0]);
        unsafe { context.Map(staging, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped)) }
    };
    if map.as_ref().err().is_some_and(|error| error.code() == DXGI_ERROR_WAS_STILL_DRAWING) {
        #[cfg(all(test, feature = "dev-log"))]
        super::gpu_diagnostics::fixture_map(diagnostic_stages[0], true);
        return Ok(None);
    }
    stage(map, "Map the capture staging texture")?;
    let guard = Mapped { context: context.clone(), staging: staging.clone(),
        #[cfg(feature = "dev-log")] diagnostic_stage: diagnostic_stages[2],
    };
    let pitch = mapped.RowPitch as usize;
    let extent = height.checked_sub(1).and_then(|last| last.checked_mul(pitch))
        .and_then(|offset| offset.checked_add(row_bytes))
        .filter(|size| *size <= isize::MAX as usize)
        .ok_or_else(|| unavailable("The capture staging extent overflowed"))?;
    if mapped.pData.is_null() || pitch < row_bytes || (mapped.DepthPitch != 0 && extent > mapped.DepthPitch as usize) {
        return Err(unavailable("The capture staging layout is invalid"));
    }
    #[cfg(all(test, feature = "dev-log"))]
    super::gpu_diagnostics::fixture_map(diagnostic_stages[0], false);
    Ok(Some((guard, Rows { data: mapped.pData.cast(), pitch, row_bytes, height })))
}

/// Measure the bare driver call for the two fixed probe layouts. Keep blocking
/// Map confined to T7 and use the same local Unmap guard as production.
#[cfg(all(test, feature = "dev-log"))]
pub(super) fn fixture_read_map(context: &ID3D11DeviceContext, staging: &ID3D11Texture2D,
    row_bytes: usize, height: usize, blocking: bool,
) -> (u128, Option<(Mapped, Rows)>) {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let flags = if blocking { 0 } else { D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32 };
    let start = std::time::Instant::now();
    let result = unsafe { context.Map(staging, 0, D3D11_MAP_READ, flags, Some(&mut mapped)) };
    let ns = start.elapsed().as_nanos();
    if !blocking && result.as_ref().err().is_some_and(|e| e.code() == DXGI_ERROR_WAS_STILL_DRAWING) {
        return (ns, None);
    }
    result.expect("staging probe Map");
    let guard = Mapped { context: context.clone(), staging: staging.clone(), diagnostic_stage: "probe_unmap" };
    let pitch = mapped.RowPitch as usize;
    let extent = (height - 1).checked_mul(pitch).and_then(|n| n.checked_add(row_bytes)).unwrap();
    assert!(!mapped.pData.is_null() && pitch >= row_bytes && extent <= isize::MAX as usize);
    assert!(mapped.DepthPitch == 0 || extent <= mapped.DepthPitch as usize);
    (ns, Some((guard, Rows { data: mapped.pData.cast(), pitch, row_bytes, height })))
}

pub(super) struct Rows {
    data: *const u8,
    pitch: usize,
    row_bytes: usize,
    height: usize,
}

// Moving the descriptor does not access the immediate context. Reading it
// requires the caller to keep the corresponding mapping alive.
unsafe impl Send for Rows {}
impl Rows {
    pub(super) fn byte_len(&self) -> usize { self.row_bytes * self.height }

    /// Safety: keep the map alive. The target must be disjoint, writable
    /// and large enough for all active bytes of this mapping.
    pub(super) unsafe fn copy_to(self, mut target: *mut u8) {
        unsafe {
            self.for_each(|chunk| {
                std::ptr::copy_nonoverlapping(chunk.as_ptr(), target, chunk.len());
                target = target.add(chunk.len());
            });
        }
    }

    /// Only for a packed destination that does not need row boundaries.
    /// For a tight mapping map_rows checked height * row_bytes against isize::MAX.
    pub(super) fn into_copy_chunks(self) -> Self {
        if self.pitch != self.row_bytes { return self; }
        let bytes = self.row_bytes * self.height;
        Self { pitch: bytes, row_bytes: bytes, height: 1, ..self }
    }

    #[cfg(all(test, feature = "dev-log"))]
    pub(super) fn fixture_pitch(&self) -> usize { self.pitch }
    #[cfg(all(test, feature = "dev-log"))]
    pub(super) fn fixture_height(&self) -> usize { self.height }

    /// Safety: keep the staging texture mapped and unavailable for GPU writes
    /// until this call returns. Row slices cannot escape the callback.
    pub(super) unsafe fn for_each(self, mut consume: impl FnMut(&[u8])) {
        for index in 0..self.height {
            consume(unsafe { std::slice::from_raw_parts(self.data.add(index * self.pitch), self.row_bytes) });
        }
    }
}

#[test]
fn still_copy_coalesces_only_tight_rows() {
    for (pitch, height, chunks) in [(4usize, 3usize, 1usize), (7, 3, 3), (4, 1, 1), (8, 1, 1)] {
        // No padding is allocated after the last row, matching the checked map extent.
        let mut source = vec![0xff; (height - 1) * pitch + 4];
        let expected: Vec<u8> = (0..(height * 4) as u8).collect();
        for (src, row) in source.chunks_mut(pitch).zip(expected.chunks_exact(4)) {
            src[..4].copy_from_slice(row);
        }
        let rows = Rows { data: source.as_ptr(), pitch, row_bytes: 4, height }.into_copy_chunks();
        assert_eq!(rows.height, chunks);
        let mut result = Vec::new();
        // source owns the complete immutable extent throughout iteration.
        unsafe { rows.for_each(|chunk| result.extend_from_slice(chunk)); }
        assert_eq!(result, expected);
    }
}

#[cfg(all(test, feature = "dev-log"))]
pub(super) fn fixture_pack_nv12(src: &[u8], width: usize) -> Arc<[u8]> {
    assert_eq!(src.len() % width, 0);
    let rows = Rows { data: src.as_ptr(), pitch: width, row_bytes: width, height: src.len() / width };
    // src is the immutable synthetic mapping for this synchronous copy.
    unsafe { rows.pack_video(None, Packing::C4).bytes }
}

#[cfg(test)]
pub(super) struct PackedVideo {
    pub bytes: Arc<[u8]>,
    #[cfg(all(test, feature = "dev-log"))]
    pub timing: PackTiming,
}

#[cfg(all(test, feature = "dev-log"))]
#[derive(Clone, Copy, Default)]
pub(super) enum Packing { C1, C2, C3, #[default] C4 }

#[cfg(all(test, feature = "dev-log"))]
pub(super) struct PackTiming {
    pub pitch: usize,
    pub chunks: usize,
    pub alloc_ns: u128,
    pub rows_ns: u128,
    pub convert_ns: Option<u128>,
}

#[cfg(test)]
impl Rows {
    /// Safety: the local guard or the capture owner's PendingCopy must keep
    /// the mapping readable until all active bytes have been copied.
    pub(super) unsafe fn pack_video(self, local: Option<Mapped>,
        #[cfg(all(test, feature = "dev-log"))] mode: Packing,
    ) -> PackedVideo {
        #[cfg(all(test, feature = "dev-log"))]
        let pitch = self.pitch;
        #[cfg(all(test, feature = "dev-log"))]
        let rows = match mode {
            Packing::C1 | Packing::C3 => self,
            Packing::C2 | Packing::C4 => self.into_copy_chunks(),
        };
        #[cfg(not(all(test, feature = "dev-log")))]
        let rows = self.into_copy_chunks();
        let size = rows.row_bytes * rows.height;
        #[cfg(all(test, feature = "dev-log"))]
        let chunks = rows.height;

        // Preserve the original Vec path exclusively for the comparison.
        #[cfg(all(test, feature = "dev-log"))]
        if matches!(mode, Packing::C1 | Packing::C2) {
            let allocation = super::gpu_diagnostics::Cpu::new("video_alloc");
            let start = std::time::Instant::now();
            let mut packed = Vec::with_capacity(size);
            let alloc_ns = start.elapsed().as_nanos();
            drop(allocation);
            let copying = super::gpu_diagnostics::Cpu::new("video_rows");
            let start = std::time::Instant::now();
            unsafe { rows.for_each(|row| packed.extend_from_slice(row)); }
            let rows_ns = start.elapsed().as_nanos();
            drop(copying);
            drop(local);
            let start = std::time::Instant::now();
            let bytes = packed.into();
            let convert_ns = Some(start.elapsed().as_nanos());
            return PackedVideo { bytes, timing: PackTiming { pitch, chunks, alloc_ns, rows_ns, convert_ns } };
        }

        #[cfg(feature = "dev-log")]
        let allocation = super::gpu_diagnostics::Cpu::new("video_alloc");
        #[cfg(all(test, feature = "dev-log"))]
        let start = std::time::Instant::now();
        let mut bytes = Arc::<[u8]>::new_uninit_slice(size);
        let dst = Arc::get_mut(&mut bytes).expect("new video allocation is unique");
        #[cfg(all(test, feature = "dev-log"))]
        let alloc_ns = start.elapsed().as_nanos();
        #[cfg(feature = "dev-log")]
        drop(allocation);
        #[cfg(feature = "dev-log")]
        let copying = super::gpu_diagnostics::Cpu::new("video_rows");
        #[cfg(all(test, feature = "dev-log"))]
        let start = std::time::Instant::now();
        // map_rows validated the extent. Each of exactly height chunks fills
        // row_bytes fresh bytes, disjoint from the source and previous writes.
        unsafe { rows.copy_to(dst.as_mut_ptr().cast::<u8>()); }
        #[cfg(all(test, feature = "dev-log"))]
        let rows_ns = start.elapsed().as_nanos();
        #[cfg(feature = "dev-log")]
        drop(copying);
        drop(local);
        // Every byte of the packed Y and UV planes was initialized above.
        PackedVideo {
            bytes: unsafe { bytes.assume_init() },
            #[cfg(all(test, feature = "dev-log"))]
            timing: PackTiming { pitch, chunks, alloc_ns, rows_ns, convert_ns: None },
        }
    }
}

#[test]
fn nv12_pack_skips_padding_in_both_planes() {
    // 4x4 NV12, four Y rows and two UV rows. No trailing allocation padding.
    let expected: Vec<u8> = (0..24).collect();
    for pitch in [4usize, 7] {
        let mut src = vec![0xff; pitch * 5 + 4];
        for (row, active) in src.chunks_mut(pitch).zip(expected.chunks_exact(4)) {
            row[..4].copy_from_slice(active);
        }
        let rows = || Rows { data: src.as_ptr(), pitch, row_bytes: 4, height: 6 };
        // Exercise the same destination write as the native path, including
        // a padded UV plane and no trailing padding after the last row.
        let mut target = [0xffu8; 26];
        unsafe { rows().into_copy_chunks().copy_to(target.as_mut_ptr().add(1)); }
        assert_eq!(&target[1..25], expected.as_slice());
        assert_eq!((target[0],target[25]), (0xff,0xff));
        // src stays live and immutable during packing.
        let packed = unsafe { rows().pack_video(None, #[cfg(feature = "dev-log")] Packing::C4) };
        assert_eq!(&*packed.bytes, expected.as_slice());
        #[cfg(feature = "dev-log")]
        assert_eq!(packed.timing.chunks, if pitch == 4 { 1 } else { 6 });
    }
}

pub(super) struct Mapped {
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    #[cfg(feature = "dev-log")] diagnostic_stage: &'static str,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new(self.diagnostic_stage);
        unsafe { self.context.Unmap(&self.staging, 0) };
    }
}

/// The luma shader with the thumbnail size it renders.
fn luma_shader() -> String {
    format!("#define THUMB_WIDTH {THUMB_WIDTH}\n#define THUMB_HEIGHT {THUMB_HEIGHT}\n{LUMA}")
}

pub(super) struct Thumbnails {
    pub completion: Option<std::rc::Rc<super::gpu_completion::Owner>>,
    device: ID3D11Device,
    shader: ID3D11PixelShader,
    target: ID3D11Texture2D,
    available: Vec<ID3D11Texture2D>,
    pending: VecDeque<(Arc<FrameMetadata>, ID3D11Texture2D, Option<super::gpu_completion::Ticket>)>,
    previous: Option<(FrameId, Vec<u8>)>,
}

impl Thumbnails {
    pub fn new(device: &ID3D11Device, painter: &Painter) -> Result<Self, ProbeError> {
        let shader = painter.pixel(&luma_shader(), s!("luma"))?;
        let target = texture(device, THUMB_WIDTH, THUMB_HEIGHT, DXGI_FORMAT_R8_UNORM, D3D11_BIND_RENDER_TARGET.0 as u32, false)?;
        let mut available = Vec::with_capacity(THUMB_SLOTS);
        for _ in 0..THUMB_SLOTS {
            available.push(texture(device, THUMB_WIDTH, THUMB_HEIGHT, DXGI_FORMAT_R8_UNORM, 0, true)?);
        }
        Ok(Self { completion: None, device: device.clone(), shader, target, available, pending: VecDeque::with_capacity(THUMB_SLOTS), previous: None })
    }

    pub fn submit(
        &mut self, painter: &Painter, context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D, frame: Arc<FrameMetadata>,
    ) -> Result<bool, ProbeError> {
        let prepared = if let Some(owner) = &self.completion {
            let Some(prepared) = owner.prepare(&self.device, super::gpu_completion::Kind::Thumbnail)? else { return Ok(false) };
            Some(prepared)
        } else { None };
        let Some(staging) = self.available.pop() else { return Ok(false) };
        {
            painter.draw(context, &self.shader, source, &self.target, THUMB_WIDTH, THUMB_HEIGHT, None,
                #[cfg(feature = "dev-log")] "thumbnail_draw")?;
        }
        {
            #[cfg(feature = "dev-log")]
            let _gpu = super::gpu_diagnostics::Scope::new(context, "thumbnail_copy");
            unsafe { context.CopyResource(&staging, &self.target); }
        }
        if prepared.is_none() {
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("thumbnail_flush");
            unsafe { context.Flush(); }
        }
        let completion = prepared.map(|prepared| prepared.submit(context)).transpose()?;
        self.pending.push_back((frame, staging, completion));
        Ok(true)
    }

    pub fn cancel(&mut self) { if self.has_pending() { self.pending.clear(); } }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn poll(&mut self, context: &ID3D11DeviceContext) -> Result<Option<(Arc<FrameMetadata>, Option<f64>)>, ProbeError> {
        if let Some(owner) = &self.completion { owner.service()?; }
        let Some((_, staging, completion)) = self.pending.front() else { return Ok(None) };
        if completion.as_ref().is_some_and(|ticket| !ticket.ready()) { return Ok(None); }
        let mut luma = Vec::new();
        if !poll_rows(context, staging, THUMB_WIDTH as usize, THUMB_HEIGHT as usize, completion.is_some(), |row| {
            luma.extend_from_slice(row);
        }, #[cfg(feature = "dev-log")] ["thumbnail_map", "thumbnail_rows", "thumbnail_unmap"])? {
            if let Some(owner) = &self.completion {
                let prepared = owner.prepare(&self.device, super::gpu_completion::Kind::Thumbnail)?
                    .ok_or_else(|| unavailable("The thumbnail completion slot is occupied"))?;
                self.pending.front_mut().expect("pending thumbnail").2 = Some(prepared.submit(context)?);
            }
            return Ok(None);
        }
        let (frame, stage, _) = self.pending.pop_front().ok_or_else(|| unavailable("The thumbnail staging queue is empty"))?;
        self.available.push(stage);
        #[cfg(feature = "dev-log")]
        let _cpu = super::gpu_diagnostics::Cpu::new("thumbnail_compare");
        let change = self.previous.take().and_then(|(previous_id, previous)| {
            if previous_id.epoch != frame.id.epoch || previous_id.sequence.0.checked_add(1) != Some(frame.id.sequence.0) {
                return None;
            }
            let difference: u32 = previous.iter().zip(&luma).map(|(a, b)| u32::from(a.abs_diff(*b))).sum();
            Some(f64::from(difference) / f64::from(255 * THUMB_WIDTH * THUMB_HEIGHT))
        });
        self.previous = Some((frame.id, luma));
        Ok(Some((frame, change)))
    }
}
