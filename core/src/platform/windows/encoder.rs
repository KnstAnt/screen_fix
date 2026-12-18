use std::{borrow::Cow, thread, time::{Duration, Instant}};

use windows::{
    Win32::{
        Foundation::LUID,
        Graphics::{Direct3D11::*, Dxgi::{IDXGIAdapter1, Common::DXGI_FORMAT_B8G8R8A8_UNORM}},
        Media::MediaFoundation::*,
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::{self, Interface},
};

use crate::package::metadata::{EncoderAttempt, EncoderStrategy, RejectedEncoder};

use super::{ProbeError, ProbeKind, capture_device, encode, gpu, h264, mf, monitor, pixels, stage, unavailable};

const MICROSOFT_H264_ENCODER: core::GUID = core::GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);
const SELF_CHECK_PICTURES: u32 = 30;
const SOFTWARE_FPS: u32 = 15;
/// Bound a faulty driver's advertised-type enumeration; exhaustion is diagnosed.
const MAX_OUTPUT_TYPES: u32 = 64;
/// The poll interval while a self-check picture converts.
const PROBE_POLL: Duration = Duration::from_millis(1);
/// The self-check found a B-frame: no smaller shape of this encoder qualifies.
const B_FRAME_FOUND: &str = "The startup encoder probe found a B-frame";
/// An admission change superseded the format request while a self-check
/// picture was awaited: the selection stops without rejecting the candidate.
const PROBE_INTERRUPTED: &str = "The encoder self-check was interrupted by an admission change";

/// The error that ends a selection because its format request was superseded.
pub(super) fn interruption() -> ProbeError {
    unavailable(PROBE_INTERRUPTED).with_kind(ProbeKind::ProbeInterrupted)
}

/// No encoder qualified, or the selection was interrupted. `rejected` holds
/// every hardware candidate rejected before (V4).
pub(super) struct SelectError {
    pub last: ProbeError,
    pub rejected: Vec<RejectedEncoder>,
}

pub(super) struct Encoder {
    pub transform: IMFTransform,
    pub asynchronous: bool,
    pub format: gpu::VideoFormat,
    strategy: EncoderStrategy,
    type_index: Option<u32>,
    activation: Option<IMFActivate>,
    _manager: Option<IMFDXGIDeviceManager>,
    pub device: Option<ID3D11Device>,
    /// Hardware candidates rejected before this encoder qualified.
    pub rejected: Vec<RejectedEncoder>,
}

/// Post-capture repair uses the existing software configuration at the original
/// dimensions/rate. Every repaired output is checked for order, IDR/no-B and
/// decoded before publication; no capture device or rescaling is involved.
pub(super) fn for_repair(size: [u32; 2], fps: u32) -> Result<Encoder, ProbeError> {
    if size.contains(&0) || size.iter().any(|side| side % 2 != 0) || fps == 0 {
        return Err(unavailable("Invalid repair video format"));
    }
    configure(None, gpu::VideoFormat { source: size, content: size, encoded: size, fps }, EncoderStrategy::Full, None)
}

pub(super) type ProbeReply = super::pipeline::channel::Sender<Result<encode::Input, ProbeError>>;

/// The capture owner keeps the converter on its device. Only the probe
/// picture crosses back to video, exactly as for a display change.
pub(super) enum Probe {
    Picture { encoding: gpu::Encoding, reply: ProbeReply, recovery: bool },
    InstallSoftware(gpu::Encoding),
}

impl Encoder {
    pub(super) fn software(&self) -> bool {
        self.activation.is_none()
    }

    pub(super) fn encoding(&self) -> gpu::Encoding {
        gpu::Encoding { format: self.format, software: self.software() }
    }

    pub(super) fn finish(mut self) -> Result<(), ProbeError> {
        self.shutdown()
    }

    /// Reopen only the selected hardware configuration. The caller owns the
    /// retry decision. Release the old transform before ActivateObject.
    pub(super) fn reactivate(mut self, report: &mut dyn FnMut(EncoderAttempt)) -> Result<Self, ProbeError> {
        let (Some(activation), Some(device)) = (self.activation.clone(), self.device.clone()) else {
            return Err(unavailable("Hardware encoder configuration is unavailable"));
        };
        let (format, strategy, type_index) = (self.format, self.strategy, self.type_index);
        let rejected = std::mem::take(&mut self.rejected);
        let hardware = Some((&activation, &device));
        let result = self.finish().and_then(|()| configure(hardware, format, strategy, type_index));
        report_attempt(hardware, format, strategy, type_index, result.as_ref().err(), report);
        let mut next = result?;
        next.rejected = rejected;
        Ok(next)
    }

    fn shutdown(&mut self) -> Result<(), ProbeError> {
        if let Some(activation) = self.activation.take() {
            stage(unsafe { activation.ShutdownObject() }, "Release the H.264 encoder")
                .map_err(|error| error.with_kind(ProbeKind::EncoderReleaseFailed))?;
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// The highest frame rate `select` can qualify for a requested pace: a
/// hardware encoder runs at the requested pace, the software fallback at
/// its fixed rate. Every bound sized before selection uses this value.
pub(super) fn max_effective_fps(requested_fps: u32) -> u32 {
    requested_fps.max(SOFTWARE_FPS)
}

/// The lowest frame rate `select` can qualify: it sets the longest slot interval.
pub(super) fn min_effective_fps(requested_fps: u32) -> u32 {
    requested_fps.min(SOFTWARE_FPS)
}

/// Qualify an encoder for a display format: each hardware candidate in turn,
/// then the software encoder at its fixed rate. `probe` supplies the
/// converted self-check picture of a candidate format. An interrupted
/// self-check ends the selection at once.
pub(super) fn select(
    adapter: &IDXGIAdapter1, luid: LUID, source: [u32; 2], requested_fps: u32,
    probe: &mut dyn FnMut(gpu::Encoding) -> Result<encode::Input, ProbeError>,
    report: &mut dyn FnMut(EncoderAttempt),
) -> Result<Encoder, SelectError> {
    let mut check = |encoder: &Encoder| self_check(encoder, probe(encoder.encoding())?, None);
    let filter = discovery_filter(luid).map_err(|last| SelectError { last, rejected: Vec::new() })?;
    let mut rejected = Vec::new();
    let reject = |name: Option<String>, error: ProbeError| RejectedEncoder {
        name, cause: Cow::Borrowed(error.stage), native_code: error.source.as_ref().map(|source| source.code().0),
    };
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let candidates = mf::enum_on_adapter(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        &input, &output, &filter).unwrap_or_else(|error| {
            rejected.push(reject(None, error));
            Vec::new()
        });

    // Probe native shape first. Lower shapes are eligible only after the
    // higher shape failed configuration or the actual encode check.
    if !candidates.is_empty() {
        match capture_device(adapter) {
            Ok(device) => for candidate in &candidates {
                match qualify(source, requested_fps, Some((candidate, &device)), &mut check, report) {
                    Ok(mut encoder) => {
                        encoder.rejected = rejected;
                        return Ok(encoder);
                    }
                    Err(error) if matches!(error.kind(), ProbeKind::ProbeInterrupted | ProbeKind::EncoderReleaseFailed) => return Err(SelectError { last: error, rejected }),
                    Err(error) => rejected.push(reject(friendly_name(candidate), error)),
                }
            },
            Err(error) => rejected.push(reject(None, error)),
        }
    }
    match qualify_software(source, &mut check, report) {
        Ok(mut encoder) => {
            encoder.rejected = rejected;
            Ok(encoder)
        }
        Err(last) => Err(SelectError { last, rejected }),
    }
}

/// Encoder discovery attributes restricted to the display adapter.
fn discovery_filter(luid: LUID) -> Result<IMFAttributes, ProbeError> {
    let attributes = mf::attributes(1)?;
    // Serialize the two 32-bit fields of the Windows LUID in ABI order.
    let mut luid_bytes = [0; 8];
    luid_bytes[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
    luid_bytes[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
    stage(unsafe { attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid_bytes) },
        "Restrict encoder discovery to the display adapter")?;
    Ok(attributes)
}

fn friendly_name(candidate: &IMFActivate) -> Option<String> {
    let length = unsafe { candidate.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) }.ok().filter(|&length| length <= 256)?;
    let mut name = vec![0_u16; length as usize + 1];
    unsafe { candidate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None) }.ok()?;
    Some(String::from_utf16_lossy(&name[..length as usize]))
}

pub(super) fn qualify_software(
    source: [u32; 2], check: &mut dyn FnMut(&Encoder) -> Result<(), ProbeError>,
    report: &mut dyn FnMut(EncoderAttempt),
) -> Result<Encoder, ProbeError> {
    qualify(source, SOFTWARE_FPS, None, check, report)
}

fn qualify(
    source: [u32; 2], fps: u32, hardware: Option<(&IMFActivate, &ID3D11Device)>,
    check: &mut dyn FnMut(&Encoder) -> Result<(), ProbeError>,
    report: &mut dyn FnMut(EncoderAttempt),
) -> Result<Encoder, ProbeError> {
    let native_limit = (source[0].max(source[1]).min(4096) + 1) & !1;
    let mut low = 2;
    let mut high = native_limit;
    let mut candidate = high;
    let mut best = None;
    let mut last_error = unavailable("No H.264 encoder accepted the display format");
    while low <= high {
        let format = gpu::VideoFormat::fit(source, candidate, fps)?;
        match try_format(hardware, format, check, report) {
            Ok(encoder) => {
                if candidate == native_limit { return Ok(encoder); }
                let (strategy, type_index) = (encoder.strategy, encoder.type_index);
                best = Some((format, strategy, type_index));
                // Release the successful probe before opening the next session.
                if let Err(error) = encoder.finish() {
                    report_attempt(hardware, format, strategy, type_index, Some(&error), report);
                    return Err(error);
                }
                low = candidate + 2;
            }
            Err(error) => {
                if terminal_probe(&error) { return Err(error); }
                last_error = error;
                high = candidate.saturating_sub(2);
            }
        }
        candidate = (low + (high.saturating_sub(low) / 2)) & !1;
    }
    let (format, strategy, type_index) = best.ok_or(last_error)?;
    check_configuration(hardware, format, strategy, type_index, check, report)
}

fn terminal_probe(error: &ProbeError) -> bool {
    matches!(error.kind(), ProbeKind::BFrameFound | ProbeKind::ProbeInterrupted | ProbeKind::EncoderReleaseFailed)
}

/// Try negotiation alternatives at one size before the existing size search
/// reduces it. The software fallback retains its established configuration.
fn try_format(
    hardware: Option<(&IMFActivate, &ID3D11Device)>, format: gpu::VideoFormat,
    check: &mut dyn FnMut(&Encoder) -> Result<(), ProbeError>,
    report: &mut dyn FnMut(EncoderAttempt),
) -> Result<Encoder, ProbeError> {
    let mut last = unavailable("No H.264 negotiation strategy qualified");
    for strategy in [EncoderStrategy::Full, EncoderStrategy::TypesFirst,
        EncoderStrategy::MinimalOutput, EncoderStrategy::EncoderType]
    {
        if hardware.is_none() && strategy != EncoderStrategy::Full { break; }
        let count = if strategy == EncoderStrategy::EncoderType { MAX_OUTPUT_TYPES } else { 1 };
        for index in 0..count {
            let type_index = (strategy == EncoderStrategy::EncoderType).then_some(index);
            match check_configuration(hardware, format, strategy, type_index, check, report) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => {
                    if terminal_probe(&error) { return Err(error); }
                    let enumeration_ended = error.kind() == ProbeKind::EncoderTypesUnavailable;
                    last = error;
                    // Includes NO_MORE_TYPES, E_NOTIMPL and other enumeration
                    // failures. Their original HRESULT is retained in the report.
                    if enumeration_ended { break; }
                    if strategy == EncoderStrategy::EncoderType && index + 1 == count {
                        last = unavailable("The H.264 advertised output type limit was reached");
                        report_attempt(hardware, format, strategy, type_index, Some(&last), report);
                    }
                }
            }
        }
    }
    Err(last)
}

fn report_attempt(
    hardware: Option<(&IMFActivate, &ID3D11Device)>, format: gpu::VideoFormat,
    strategy: EncoderStrategy, type_index: Option<u32>, error: Option<&ProbeError>,
    report: &mut dyn FnMut(EncoderAttempt),
) {
    report(EncoderAttempt {
        name: hardware.and_then(|(candidate, _)| friendly_name(candidate)),
        software: hardware.is_none(), source: format.source, size: format.encoded, fps: format.fps,
        strategy, type_index, qualified: error.is_none(),
        cause: error.map(|error| Cow::Borrowed(error.stage)),
        native_code: error.and_then(|error| error.source.as_ref().map(|source| source.code().0)),
    });
}

fn check_configuration(
    hardware: Option<(&IMFActivate, &ID3D11Device)>, format: gpu::VideoFormat,
    strategy: EncoderStrategy, type_index: Option<u32>,
    check: &mut dyn FnMut(&Encoder) -> Result<(), ProbeError>,
    report: &mut dyn FnMut(EncoderAttempt),
) -> Result<Encoder, ProbeError> {
    let result = configure(hardware, format, strategy, type_index).and_then(|encoder| {
        match check(&encoder) {
            Ok(()) => Ok(encoder),
            Err(error) => {
                // ShutdownObject clears IMFActivate's cached instance. Never
                // reuse a failed or partially configured transform.
                encoder.finish()?;
                Err(error)
            }
        }
    });
    report_attempt(hardware, format, strategy, type_index, result.as_ref().err(), report);
    result
}

fn configure(
    hardware: Option<(&IMFActivate, &ID3D11Device)>, format: gpu::VideoFormat,
    strategy: EncoderStrategy, type_index: Option<u32>,
) -> Result<Encoder, ProbeError> {
    let transform = match hardware {
        Some((candidate, _)) => stage(unsafe { candidate.ActivateObject() }, "Activate the adapter H.264 encoder"),
        None => stage(unsafe { CoCreateInstance(&MICROSOFT_H264_ENCODER, None, CLSCTX_INPROC_SERVER) },
            "Activate the Microsoft software H.264 encoder"),
    }.map_err(|error| type_setup_error(error, strategy, false))?;
    let mut encoder = Encoder {
        transform, asynchronous: false, format, strategy, type_index, activation: hardware.map(|(activation, _)| activation.clone()),
        _manager: None, device: hardware.map(|(_, device)| device.clone()), rejected: Vec::new(),
    };
    let mut advertised_read = false;
    let configured = (|| {
        if let Some((_, device)) = hardware {
            let attributes = stage(unsafe { encoder.transform.GetAttributes() }, "Read the hardware H.264 encoder properties")?;
            // An absent flag denotes a synchronous MFT. Preserve other HRESULTs.
            encoder.asynchronous = match unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) } {
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => false,
                result => stage(result, "Read the H.264 encoder asynchronous mode")? != 0,
            };
            if encoder.asynchronous {
                stage(unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }, "Unlock the asynchronous encoder")?;
            }
            if unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 0 {
                return Err(unavailable("The adapter H.264 encoder cannot receive D3D11 surfaces"));
            }
            let (token, manager) = mf::device_manager()?;
            stage(unsafe { manager.ResetDevice(device, token) }, "Attach the H.264 encoder D3D11 device")?;
            stage(unsafe { encoder.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) },
                "Pass the D3D11 device to the adapter H.264 encoder")?;
            encoder._manager = Some(manager);
        }

        configure_types(&encoder.transform, format, strategy, type_index, &mut advertised_read)
    })();
    if let Err(error) = configured {
        encoder.finish()?;
        return Err(type_setup_error(error, strategy, advertised_read));
    }
    Ok(encoder)
}

// An index is eligible to advance only after that advertised type was read.
// Activation/device/input failures describe the whole strategy, not an index.
fn type_setup_error(error: ProbeError, strategy: EncoderStrategy, advertised_read: bool) -> ProbeError {
    if strategy == EncoderStrategy::EncoderType && !advertised_read {
        error.with_kind(ProbeKind::EncoderTypesUnavailable)
    } else {
        error
    }
}

fn configure_types(
    transform: &IMFTransform, format: gpu::VideoFormat,
    strategy: EncoderStrategy, type_index: Option<u32>, advertised_read: &mut bool,
) -> Result<(), ProbeError> {
    encode::disable_b_frames(transform)?;
    if strategy == EncoderStrategy::Full {
        encode::set_properties(transform, format.fps, format.bitrate())?;
    }
    let input = video_type(&MFVideoFormat_NV12, format)?;
    let mut input_set = false;
    let output = if strategy == EncoderStrategy::EncoderType {
        // Encoder-provided types can depend on the input. Each index is tried
        // on its own transform, so rejection cannot contaminate the next one.
        match unsafe { transform.SetInputType(0, &input, 0) } {
            Ok(()) => input_set = true,
            // Output-first MFTs may still advertise types without an input.
            Err(error) if error.code() == MF_E_TRANSFORM_TYPE_NOT_SET => {}
            Err(error) => return stage(Err(error), "Negotiate NV12 input")
                .map_err(|error| error.with_kind(ProbeKind::EncoderTypesUnavailable)),
        }
        let advertised = stage(unsafe { transform.GetOutputAvailableType(0, type_index.unwrap_or(0)) },
            "Read an advertised H.264 output type")
            .map_err(|error| error.with_kind(ProbeKind::EncoderTypesUnavailable))?;
        *advertised_read = true;
        if stage(unsafe { advertised.GetGUID(&MF_MT_MAJOR_TYPE) }, "Read the advertised major type")? != MFMediaType_Video
            || stage(unsafe { advertised.GetGUID(&MF_MT_SUBTYPE) }, "Read the advertised subtype")? != MFVideoFormat_H264
        {
            return Err(unavailable("The advertised output type is not H.264 video"));
        }
        // Clone before editing even if a driver returns an internally held type.
        let output = mf::media_type()?;
        stage(unsafe { advertised.CopyAllItems(&output) }, "Copy the advertised H.264 output type")?;
        set_video_shape(&output, &MFVideoFormat_H264, format)?;
        output
    } else if strategy == EncoderStrategy::MinimalOutput {
        let output = mf::media_type()?;
        set_video_shape(&output, &MFVideoFormat_H264, format)?;
        output
    } else {
        video_type(&MFVideoFormat_H264, format)?
    };
    stage(unsafe { output.SetUINT32(&MF_MT_AVG_BITRATE, format.mean_bitrate()) }, "Set the H.264 mean bitrate")?;
    stage(unsafe { output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32) }, "Set the H.264 High profile")?;
    stage(unsafe { transform.SetOutputType(0, &output, 0) }, "Negotiate H.264 output")?;
    if !input_set {
        stage(unsafe { transform.SetInputType(0, &input, 0) }, "Negotiate NV12 input")?;
    }
    if strategy != EncoderStrategy::Full {
        encode::set_properties(transform, format.fps, format.bitrate())?;
    }
    Ok(())
}

/// Convert one self-check picture of `format` on the capture device. Only the
/// owner of that device's immediate context calls this.
pub(super) struct ProbeInput {
    _source: ID3D11Texture2D,
    converter: gpu::Converter,
    sample: gpu::PendingSample,
    pub deadline: Instant,
}
impl ProbeInput {
    pub fn into_converter(self) -> gpu::Converter { self.converter }

    pub fn release_discarded_copy(&mut self) -> Result<bool, ProbeError> {
        self.converter.release_discarded_copy()
    }

    pub fn start(device: &ID3D11Device, encoding: gpu::Encoding,
        completion: Option<std::rc::Rc<super::gpu_completion::Owner>>,
        downloads: Option<(super::readback::Downloads, super::pipeline::Notify)>,
    ) -> Result<Self, ProbeError> {
        let [width, height] = encoding.format.source;
        let mut converter = gpu::Converter::new(device, encoding)?;
        converter.completion = completion;
        converter.downloads = downloads;
        let source = pixels::texture(device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET.0 as u32, false)?;
        let mut target: Option<ID3D11RenderTargetView> = None;
        stage(unsafe { device.CreateRenderTargetView(&source, None, Some(&mut target)) }, "Create the startup encoder probe surface")?;
        let target = target.ok_or_else(|| unavailable("The startup encoder probe surface is unavailable"))?;
        let context = stage(unsafe { device.GetImmediateContext() }, "Get the startup encoder probe context")?;
        unsafe { context.ClearRenderTargetView(&target, &[0.12, 0.30, 0.70, 1.0]) };
        let pending = converter.submit(&source, width as i32, height as i32)?
            .ok_or_else(|| unavailable("The startup encoder probe could not allocate an NV12 surface"))?;
        Ok(Self { _source: source, converter, sample: pending, deadline: Instant::now() + monitor::CONVERSION_DEADLINE })
    }
    pub fn poll(&mut self) -> Result<Option<encode::Input>, ProbeError> {
        if self.converter.ready(&self.sample)? {
            match self.converter.input(&self.sample)? {
                std::task::Poll::Ready(Some(input)) => return Ok(Some(input)),
                std::task::Poll::Ready(None) => return Err(unavailable("The startup probe has no encoder input")),
                std::task::Poll::Pending => {}
            }
        }
        if Instant::now() >= self.deadline { return Err(unavailable("The startup encoder probe conversion timed out")); }
        Ok(None)
    }
}

pub(super) fn probe_input(device: &ID3D11Device, encoding: gpu::Encoding) -> Result<encode::Input, ProbeError> {
    let mut probe = ProbeInput::start(device, encoding, None, None)?;
    loop {
        if let Some(input) = probe.poll()? { return Ok(input); }
        thread::sleep(PROBE_POLL);
    }
}

pub(super) type LiveCheck<'a> = (
    std::sync::Arc<super::pipeline::channel::Wake>,
    &'a mut dyn FnMut() -> Result<(), ProbeError>,
);

/// The startup self-check: `SELF_CHECK_PICTURES` copies of one picture,
/// paced at the format's rate, with an IDR forced halfway.
struct Check<'a> {
    admission: Option<LiveCheck<'a>>,
    format: gpu::VideoFormat,
    input: encode::Input,
    pace_origin: Instant,
    sent: u32,
    received: u32,
    headers: h264::Headers,
}

impl Check<'_> {
    fn ticks(&self, index: u32) -> i64 {
        i64::from(index) * 10_000_000 / i64::from(self.format.fps)
    }
}

impl encode::EncodeOwner for Check<'_> {
    fn codec_wake(&self) -> std::sync::Arc<super::pipeline::channel::Wake> {
        self.admission.as_ref().map(|(wake, _)| wake.clone()).unwrap_or_default()
    }

    fn observe_admission(&mut self) -> Result<bool, ProbeError> {
        if let Some((_, check)) = &mut self.admission { check()?; }
        Ok(false)
    }

    fn next_frame(&mut self) -> Result<encode::Next, ProbeError> {
        if self.sent == SELF_CHECK_PICTURES {
            return Ok(encode::Next::End);
        }
        let index = self.sent;
        let pts = self.ticks(index);
        if self.pace_origin.elapsed() < Duration::from_nanos(pts as u64 * 100) {
            return Ok(encode::Next::Wait(Some(self.pace_origin + Duration::from_nanos(pts as u64 * 100))));
        }
        self.sent += 1;
        Ok(encode::Next::Frame(encode::Picture { input: self.input.clone(), pts,
            duration: self.ticks(index + 1) - pts, force_idr: index == SELF_CHECK_PICTURES / 2 }))
    }

    fn prefix_drained(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        let index = self.received;
        if index >= SELF_CHECK_PICTURES || stage(unsafe { sample.GetSampleTime() }, "Read the startup H.264 PTS")? != self.ticks(index) {
            return Err(unavailable("The startup encoder probe did not preserve the submitted picture order"));
        }
        if index == 0 {
            let format = self.format;
            let media_type = stage(unsafe { transform.GetOutputCurrentType(0) }, "Read the startup H.264 media type")?;
            let video_size = stage(unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }, "Read the qualified H.264 dimensions")?;
            let rate = stage(unsafe { media_type.GetUINT64(&MF_MT_FRAME_RATE) }, "Read the qualified H.264 frame rate")?;
            if video_size != mf::pack(format.encoded[0], format.encoded[1]) || rate != mf::pack(format.fps, 1)
            {
                return Err(unavailable("The H.264 probe returned a different size or frame rate"));
            }
            self.headers.read_media_type(&media_type)?;
        }
        let picture = self.headers.inspect(sample)?;
        if picture.b_slice {
            return Err(unavailable(B_FRAME_FOUND).with_kind(ProbeKind::BFrameFound));
        }
        if index == 0 || index == SELF_CHECK_PICTURES / 2 {
            self.headers.segment_header(&picture)?;
        }
        self.received += 1;
        Ok(1)
    }
}

// Reuse the production H.264 output checks without startup pacing.
#[cfg(all(test, feature = "dev-log"))]
pub(super) fn fixture_output_check(format: gpu::VideoFormat, input: encode::Input) -> (u32, impl encode::EncodeOwner) {
    (SELF_CHECK_PICTURES, Check { admission: None,
        format, input,
        pace_origin: Instant::now(), sent: 0, received: 0, headers: h264::Headers::default(),
    })
}

pub(super) fn check_nv12_contract(info: &MFT_INPUT_STREAM_INFO, length: u32) -> Result<(), ProbeError> {
    if info.dwFlags & MFT_INPUT_STREAM_PROCESSES_IN_PLACE.0 as u32 != 0
        || info.cbAlignment > 1 || info.cbSize > length {
        return Err(unavailable("The software encoder cannot use immutable packed NV12 input"));
    }
    Ok(())
}

pub(super) fn self_check(encoder: &Encoder, input: encode::Input,
    admission: Option<LiveCheck<'_>>) -> Result<(), ProbeError> {
    if let encode::Input::Nv12(frame) = &input {
        let mut info = MFT_INPUT_STREAM_INFO::default();
        stage(unsafe { encoder.transform.GetInputStreamInfo(0, &mut info) }, "Read software NV12 input contract")?;
        check_nv12_contract(&info, frame.length)?;
    }
    let mut probe = Check { admission,
        format: encoder.format, input, pace_origin: Instant::now(), sent: 0, received: 0, headers: h264::Headers::default(),
    };
    let submitted = encode::record(encoder, &mut probe)?;
    if submitted != SELF_CHECK_PICTURES as usize || probe.received != SELF_CHECK_PICTURES {
        return Err(unavailable("The startup encoder probe did not encode all 30 submitted pictures"));
    }
    // The same negotiated instance is reused after resetting the probe prefix.
    stage(unsafe { encoder.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }, "Clear the startup encoder probe prefix")
}

fn video_type(subtype: &core::GUID, format: gpu::VideoFormat) -> Result<IMFMediaType, ProbeError> {
    let media_type = mf::media_type()?;
    set_video_shape(&media_type, subtype, format)?;
    signal_color(&media_type)?;
    Ok(media_type)
}

fn set_video_shape(media_type: &IMFMediaType, subtype: &core::GUID, format: gpu::VideoFormat) -> Result<(), ProbeError> {
    stage((|| unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, mf::pack(format.encoded[0], format.encoded[1]))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, mf::pack(format.fps, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, mf::pack(1, 1))?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
    })(), "Configure the native video format")
}

/// The converter's unchanged color contract also labels the MP4 media type
/// when an encoder negotiates without optional color attributes. Explicit
/// conflicting SPS VUI is rejected by Headers before any segment is opened.
pub(super) fn signal_color(media_type: &IMFMediaType) -> Result<(), ProbeError> {
    stage((|| unsafe {
        media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_22.0 as u32)?;
        media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
    })(), "Set the video color metadata")
}

#[cfg(test)]
pub(super) mod empty_epochs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "manual Windows encoder qualification; automatic selection and forced software H.264"]
    fn e5_encoder_selected_and_forced_software() {
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let _runtime = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        let device = super::super::event_api_tests::device();
        let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast().unwrap();
        let adapter: IDXGIAdapter1 = unsafe { dxgi.GetAdapter() }.unwrap().cast().unwrap();
        let desc = unsafe { adapter.GetDesc1() }.unwrap();
        let started = Instant::now();
        let selected = select(&adapter, desc.AdapterLuid, [1920, 1080], 30,
            &mut |encoding| probe_input(&device, encoding), &mut |_| {})
            .unwrap_or_else(|error| panic!("{}", error.last));
        // select already performs the retained 30-picture H.264 self-check:
        // order/PTS, negotiated shape/rate, no B slices and forced IDR.
        println!("E5 encoder selected software={} size={:?} fps={} pictures={} selection_ms={}",
            selected.software(), selected.format.encoded, selected.format.fps,
            SELF_CHECK_PICTURES, started.elapsed().as_millis());
        selected.finish().unwrap_or_else(|e| panic!("{e}"));

        let format = gpu::VideoFormat::fit([1920, 1080], 1920, SOFTWARE_FPS).unwrap_or_else(|e| panic!("{e}"));
        let software = configure(None, format, EncoderStrategy::Full, None).unwrap_or_else(|e| panic!("{e}"));
        let input = probe_input(&device, software.encoding()).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(&input, encode::Input::Nv12(_)));
        let started = Instant::now();
        self_check(&software, input, None).unwrap_or_else(|e| panic!("{e}"));
        println!("E5 encoder forced software size={:?} fps={} pictures={} encode_ms={}",
            format.encoded, format.fps, SELF_CHECK_PICTURES, started.elapsed().as_millis());
        software.finish().unwrap_or_else(|e| panic!("{e}"));
        encode::check_delayed_sample_release();
    }

    #[test]
    fn advertised_type_setup_failure_ends_enumeration() {
        let error = || stage::<()>(Err(core::Error::from_hresult(MF_E_INVALIDMEDIATYPE)),
            "Negotiate H.264 output").unwrap_err();
        let setup = type_setup_error(error(), EncoderStrategy::EncoderType, false);
        assert_eq!(setup.kind(), ProbeKind::EncoderTypesUnavailable);
        assert_eq!(setup.stage, "Negotiate H.264 output");
        assert_eq!(setup.source.as_ref().map(|error| error.code()), Some(MF_E_INVALIDMEDIATYPE));
        // A rejected type that actually was read permits the next index.
        assert_eq!(type_setup_error(error(), EncoderStrategy::EncoderType, true).kind(), ProbeKind::Other);
        // The original full strategy still participates in the size search.
        assert_eq!(type_setup_error(error(), EncoderStrategy::Full, false).kind(), ProbeKind::Other);
    }
}
