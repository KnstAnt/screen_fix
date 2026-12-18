use std::{
    mem::ManuallyDrop,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use windows::{
    Win32::{Graphics::{Direct3D11::{ID3D11Texture2D, ID3D11Device}, Dxgi::IDXGIResource}, Media::MediaFoundation::*, System::Variant::VARIANT},
    core::{self as win_core, GUID, Interface, Ref, implement},
};

pub(super) mod nv12;

use super::{ProbeError, ProbeKind, mf, pipeline::channel, stage, unavailable};

#[cfg(all(test, feature = "dev-log"))]
pub(super) mod mf_input;

/// Inputs submitted to the encoder and not yet returned, and inputs whose
/// sample the encoder still holds: each is bounded by this count.
pub(super) const MAX_INPUTS: usize = 3;
/// The encoder must make progress within this interval, sleep excluded.
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(5);
const PROGRESS_TIMEOUT_MESSAGE: &str = "The H.264 encoder failed to make progress within 5 seconds";
/// Outstanding input requests an asynchronous encoder can issue.
const MAX_INPUT_REQUESTS: u32 = 64;
/// The largest output buffer the caller allocates for a synchronous encoder.
const MAX_OUTPUT_BUFFER_BYTES: u32 = 32 * 1024 * 1024;
#[derive(Clone)]
pub(super) enum Input {
    Texture(Arc<ID3D11Texture2D>),
    Memory(Arc<[u8]>),
    Nv12(Arc<nv12::Frame>),
}

/// One picture for the encoder: its input, timing in 100 ns and whether it
/// must be an IDR.
pub(super) struct Picture {
    pub input: Input,
    pub pts: i64,
    pub duration: i64,
    pub force_idr: bool,
}

pub(super) enum Next {
    Frame(Picture),
    Wait(Option<Instant>),
    Advance,
    DrainPrefix,
    End,
}

/// The owner of one encoder stream: it supplies pictures and takes the
/// encoded output, on the encoder's thread.
pub(super) trait EncodeOwner {
    #[cfg(test)]
    fn fixture_reject_input(&mut self, _pts: i64) -> bool { false }
    #[cfg(all(test, feature = "dev-log"))]
    fn mf_probe(&mut self) -> Option<&mut mf_input::Probe> { None }
    #[cfg(all(test, feature = "dev-log"))]
    fn fixture_attached(&mut self, _sample: &IMFSample, _active: usize) {}
    #[cfg(all(test, feature = "dev-log"))]
    fn fixture_busy(&mut self, _pts: i64) {}
    #[cfg(all(test, feature = "dev-log"))]
    fn fixture_input(&mut self, _at: Instant) {}
    #[cfg(feature = "dev-log")]
    fn input_id(&self, pts: i64) -> [u64; 3] { [0, 0, pts as u64] }
    /// Returns true after a system suspend: time asleep is not encoder time.
    fn observe_admission(&mut self) -> Result<bool, ProbeError>;
    fn codec_wake(&self) -> Arc<channel::Wake> { Arc::default() }
    fn owner_deadline(&mut self) -> Option<Instant> { None }
    fn next_frame(&mut self) -> Result<Next, ProbeError>;
    /// Recheck the selected input while the codec still has no ownership of it.
    /// Repair and qualification encode immutable inputs.
    fn withdraw_pending(&mut self, _pts: i64) -> Result<bool, ProbeError> { Ok(false) }
    /// The encoder completed the drain that `Next::DrainPrefix` requested.
    fn prefix_drained(&mut self) -> Result<(), ProbeError>;
    /// Take one encoded picture. Returns the submitted inputs it retires.
    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError>;
}

pub(super) fn codec_value(codec: &ICodecAPI, key: &GUID, value: u32, operation: &'static str) -> Result<(), ProbeError> {
    // The generated SetValue wrapper accepts any nonnegative HRESULT.
    // S_FALSE denotes a read-only property and is not a successful change.
    let variant = VARIANT::from(value);
    let result = unsafe { (codec.vtable().SetValue)(codec.as_raw(), key, &variant) };
    if result == windows::Win32::Foundation::S_FALSE {
        return Err(unavailable(operation));
    }
    stage(result.ok(), operation)
}

/// VID-5 requires this control before SetOutputType, even when other codec
/// properties are applied after media-type negotiation.
pub(super) fn disable_b_frames(encoder: &IMFTransform) -> Result<(), ProbeError> {
    let codec: ICodecAPI = stage(encoder.cast(), "Get the H.264 encoder controls")?;
    let supported = unsafe { (codec.vtable().IsSupported)(codec.as_raw(), &CODECAPI_AVEncMPVDefaultBPictureCount) };
    if supported == windows::Win32::Foundation::S_OK {
        codec_value(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0, "Disable H.264 B-frames")?;
    }
    Ok(())
}

pub(super) fn set_properties(encoder: &IMFTransform, fps: u32, cap: u32) -> Result<(), ProbeError> {
    let codec: ICodecAPI = stage(encoder.cast(), "Get the H.264 encoder controls")?;
    let latency = unsafe { (codec.vtable().IsSupported)(codec.as_raw(), &CODECAPI_AVLowLatencyMode) };
    if latency == windows::Win32::Foundation::S_OK {
        // This property expects VT_BOOL, unlike the bitrate and GOP controls.
        let low_latency = VARIANT::from(true);
        let _ = unsafe { codec.SetValue(&CODECAPI_AVLowLatencyMode, &low_latency) };
    }
    codec_value(&codec, &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32, "Set peak-constrained H.264 VBR")?;
    codec_value(&codec, &CODECAPI_AVEncCommonMaxBitRate, cap, "Set the H.264 peak bitrate")?;
    codec_value(&codec, &CODECAPI_AVEncMPVGOPSize, 2 * fps, "Set the two-second H.264 GOP")?;
    Ok(())
}

/// The progress of one encoder stream between its owner and the encoder.
struct Stream {
    /// The last encoder progress, for the progress timeout.
    activity: Instant,
    submitted: usize,
    draining: bool,
    /// The drain ends an approval prefix; the stream restarts after it.
    prefix_drain: bool,
    /// Input requests of an asynchronous encoder not yet served.
    requested: u32,
    /// Inputs submitted and not yet returned.
    outstanding: usize,
    /// The next picture, and since when it waits for the encoder.
    pending: Option<(Picture, Instant)>,
}

impl Stream {
    fn deadline(&self, slot: Option<Instant>, owner: Option<Instant>) -> Option<Instant> {
        let progress = (self.draining || self.outstanding != 0).then(|| self.activity + PROGRESS_TIMEOUT);
        let pending = self.pending.as_ref().map(|(_, since)| *since + PROGRESS_TIMEOUT);
        slot.into_iter().chain(progress).chain(pending).chain(owner).min()
    }

    /// Restart the progress timeout, also for the waiting picture.
    fn resume(&mut self) {
        self.activity = Instant::now();
        if let Some((_, since)) = &mut self.pending { *since = self.activity; }
    }

    /// Hand an encoded picture to the owner. Time in the owner's output step
    /// (rotation, a wait for a verifier slot) is not encoder time.
    fn retire(&mut self, owner: &mut impl EncodeOwner, encoder: &IMFTransform, sample: &IMFSample) -> Result<(), ProbeError> {
        let retired = owner.output(encoder, sample)?;
        self.outstanding = self.outstanding.checked_sub(retired)
            .ok_or_else(|| unavailable("The H.264 encoder returned an unsolicited picture"))?;
        self.resume();
        Ok(())
    }

    /// The approval prefix drained: restart the stream for the next prefix.
    fn restart_after_prefix(&mut self, owner: &mut impl EncodeOwner, encoder: &IMFTransform) -> Result<(), ProbeError> {
        owner.prefix_drained()?;
        message(encoder, MFT_MESSAGE_NOTIFY_START_OF_STREAM)?;
        self.requested = 0;
        self.outstanding = 0;
        self.draining = false;
        self.prefix_drain = false;
        self.activity = Instant::now();
        Ok(())
    }

    fn drain(&mut self, encoder: &IMFTransform) -> Result<(), ProbeError> {
        self.draining = true;
        self.activity = Instant::now();
        message(encoder, MFT_MESSAGE_COMMAND_DRAIN)
    }
}

/// Observations at allocation/submission, not an estimate of native codec RAM.
#[derive(Default)]
struct ResourcePeaks {
    #[cfg(feature = "dev-log")]
    leases: usize,
    #[cfg(feature = "dev-log")] outstanding: usize,
    #[cfg(feature = "dev-log")] input_bytes: u32,
    #[cfg(feature = "dev-log")] output_capacity: u32,
    #[cfg(feature = "dev-log")] output_bytes: u32,
}
#[cfg(feature = "dev-log")]
impl Drop for ResourcePeaks {
    fn drop(&mut self) {
        crate::devlog::devlog!("encoder_resources", "lease_peak={} outstanding_peak={} input_bytes_peak={} output_capacity_peak={} output_bytes_peak={}",
            self.leases, self.outstanding, self.input_bytes, self.output_capacity, self.output_bytes);
    }
}

// One outstanding BeginGetEvent, one reply. Only the encoder owner rearms
// after consuming the reply. No COM objects cross the application FIFO.
#[implement(IMFAsyncCallback)]
struct EncoderEvent {
    reply: channel::Sender<win_core::Result<u32>>,
}

impl IMFAsyncCallback_Impl for EncoderEvent_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> win_core::Result<()> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<'_, IMFAsyncResult>) -> win_core::Result<()> {
        let read = || -> win_core::Result<u32> {
            let result = result.ok()?;
            let source: IMFMediaEventGenerator = unsafe { result.GetState()? }.cast()?;
            let event = unsafe { source.EndGetEvent(result)? };
            unsafe { event.GetStatus()? }.ok()?;
            unsafe { event.GetType() }
        };
        self.reply.send(read());
        Ok(())
    }
}

struct Events {
    source: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    reply: channel::Receiver<win_core::Result<u32>>,
    armed: bool,
}

impl Events {
    fn arm(&mut self) -> Result<(), ProbeError> {
        if !self.armed {
            mft(unsafe { self.source.BeginGetEvent(&self.callback, &self.source) }, "Request H.264 encoder event")?;
            self.armed = true;
        }
        Ok(())
    }
}

fn wait_for_codec(owner: &mut impl EncodeOwner, stream: &Stream, wake: &channel::Wake,
    slot: Option<Instant>, events: &mut Option<Events>) -> Result<(), ProbeError> {
    if let Some(events) = events
        && (stream.draining || stream.outstanding != 0 || (stream.pending.is_some() && stream.requested == 0)) {
        events.arm()?;
    }
    let deadline = stream.deadline(slot, owner.owner_deadline());
    #[cfg(feature = "dev-log")]
    let _timing = crate::platform::windows::video_diagnostics::owner_span(
        crate::platform::windows::video_diagnostics::Stage::CodecPark, [0; 3]);
    if !wake.take() { wake.wait(deadline); }
    Ok(())
}

pub(super) fn record(
    configured: &super::encoder::Encoder, owner: &mut impl EncodeOwner,
) -> Result<usize, ProbeError> {
    let mut peaks = ResourcePeaks::default();
    let encoder = &configured.transform;
    let device = configured.device.as_ref();
    let asynchronous = configured.asynchronous;
    let wake = owner.codec_wake();
    wake.bind();
    let mut events = if asynchronous {
        let (send, reply) = channel::channel_with_capacity(wake.clone(), 1);
        Some(Events {
            source: mft(encoder.cast(), "Get encoder events")?,
            callback: EncoderEvent { reply: send }.into(), reply, armed: false,
        })
    } else { None };
    let codec: ICodecAPI = mft(encoder.cast(), "Get the H.264 encoder controls")?;
    let info = mft(unsafe { encoder.GetOutputStreamInfo(0) }, "Read the H.264 output buffer contract")?;
    let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    let mut output_buffer = if info.dwFlags & provides != 0 { None } else {
        Some(allocate_sample(info.cbSize, info.cbAlignment.saturating_sub(1), &mut peaks)?)
    };
    message(encoder, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING)?;
    message(encoder, MFT_MESSAGE_NOTIFY_START_OF_STREAM)?;

    let result = (|| {
        let mut stream = Stream {
            activity: Instant::now(), submitted: 0, draining: false, prefix_drain: false, requested: 0, outstanding: 0,
            pending: None,
        };
        let mut imports = Vec::new();
        let mut sync_output = false;
        #[cfg(test)]
        let (mut need_input, mut have_output, mut drains, mut turns) = (0u64, 0u64, 0u64, 0u64);
        #[cfg(test)]
        let mut prefix_drains = 0u64;
        #[cfg(test)]
        let (mut accepted_requests, mut discarded_requests, mut peak) = (0usize, 0usize, 0u32);
        let active = Arc::new(());
        #[cfg(feature = "dev-log")]
        let mut last_input = Weak::<nv12::Frame>::new();
        #[cfg(feature = "dev-log")]
        let mut blocked_since = None;
        loop {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_poll();
            #[cfg(test)]
            { turns += 1; }
            if owner.observe_admission()? {
                stream.resume();
            }
            if ((stream.draining || stream.outstanding != 0) && stream.activity.elapsed() >= PROGRESS_TIMEOUT)
                || stream.pending.as_ref().is_some_and(|(_, since)| since.elapsed() >= PROGRESS_TIMEOUT)
            {
                return Err(unavailable(PROGRESS_TIMEOUT_MESSAGE).with_kind(ProbeKind::EncoderStream));
            }
            let mut slot_deadline = None;
            if let Some(events) = &mut events {
                if events.armed && let Ok(result) = events.reply.try_recv() {
                        events.armed = false;
                        let kind = mft(result, "Read H.264 encoder event")?;
                        #[cfg(test)]
                        {
                            need_input += u64::from(kind == METransformNeedInput.0 as u32);
                            have_output += u64::from(kind == METransformHaveOutput.0 as u32);
                            drains += u64::from(kind == METransformDrainComplete.0 as u32);
                        }
                        if kind == METransformNeedInput.0 as u32 && !stream.draining {
                            #[cfg(test)]
                            { accepted_requests += 1; }
                            stream.requested = stream.requested.checked_add(1)
                                .filter(|value| *value <= MAX_INPUT_REQUESTS)
                                .ok_or_else(|| unavailable("The encoder issued too many outstanding input requests"))?;
                        } else if kind == METransformHaveOutput.0 as u32 {
                            if let Output::Sample(sample) = read_output(encoder, &mut output_buffer, &mut peaks)? {
                                stream.retire(owner, encoder, &sample)?;
                            }
                            // Work in output order before taking another input request.
                            continue;
                        } else if kind == METransformDrainComplete.0 as u32 && stream.draining {
                            if !stream.prefix_drain {
                                break;
                            }
                            #[cfg(test)]
                            { discarded_requests += stream.requested as usize; prefix_drains += 1; }
                            stream.restart_after_prefix(owner, encoder)?;
                            continue;
                        }
                }
            } else if stream.draining || sync_output {
                #[cfg(all(test, feature = "dev-log"))]
                let busy = owner.mf_probe().is_some_and(|p| p.busy());
                let output = read_output(encoder, &mut output_buffer, &mut peaks)?;
                #[cfg(all(test, feature = "dev-log"))]
                if busy && let Some(p) = owner.mf_probe() {
                    p.output_poll(matches!(&output, Output::NeedInput));
                }
                match output {
                    Output::Sample(sample) => {
                        stream.retire(owner, encoder, &sample)?;
                        continue;
                    }
                    Output::NeedInput if stream.draining => {
                        if !stream.prefix_drain {
                            break;
                        }
                        // A synchronous encoder issues no input requests.
                        stream.restart_after_prefix(owner, encoder)?;
                        continue;
                    }
                    Output::NeedInput => sync_output = false,
                    // Successful output without a picture can carry stream events.
                    Output::Empty => continue,
                }
            }
            if !stream.draining && stream.pending.is_none() {
                match owner.next_frame()? {
                    Next::Frame(picture) => stream.pending = Some((picture, Instant::now())),
                    Next::Wait(until) => slot_deadline = until,
                    Next::Advance => continue,
                    Next::DrainPrefix => {
                        stream.prefix_drain = true;
                        stream.drain(encoder)?;
                        continue;
                    }
                    Next::End => {
                        message(encoder, MFT_MESSAGE_NOTIFY_END_OF_STREAM)?;
                        // An async Start can queue NeedInput even without a picture.
                        // Finish its Drain before reusing this transform.
                        if stream.submitted == 0 && !asynchronous { break; }
                        stream.drain(encoder)?;
                        continue;
                    }
                }
            }
            // A repeat keeps the original pending slot and progress deadline.
            // Only the video owner can acquire a lease. MF can only retire it.
            if let Some((Picture { input: Input::Nv12(frame), pts: _pts, .. }, _)) = &stream.pending
                && frame.busy()
            {
                #[cfg(all(test, feature = "dev-log"))]
                owner.fixture_busy(*_pts);
                #[cfg(feature = "dev-log")]
                blocked_since.get_or_insert_with(Instant::now);
                wait_for_codec(owner, &stream, &wake, slot_deadline, &mut events)?;
                continue;
            }
            #[cfg(feature = "dev-log")]
            if let Some(start) = blocked_since.take() {
                let (picture, _) = stream.pending.as_ref().expect("busy input stays pending");
                super::video_diagnostics::owner_record(super::video_diagnostics::Stage::Nv12Pending,
                    start.elapsed(), owner.input_id(picture.pts));
            }
            if !stream.draining && (events.is_none() || stream.requested > 0) && stream.outstanding < MAX_INPUTS
                && let Some((Picture { input, pts, duration, force_idr }, _)) =
                    stream.pending.take_if(|_| Arc::strong_count(&active) <= MAX_INPUTS)
            {
                #[cfg(all(test, feature = "dev-log"))]
                let (input, prepared) = if let Some(probe) = owner.mf_probe() {
                    let (lease, frame) = probe.prepare(&input)?;
                    (lease, Some(frame))
                } else { (input, None) };
                #[cfg(feature = "dev-log")]
                let timing = if let Input::Nv12(frame) = &input {
                    Some((Arc::downgrade(frame), frame.ready))
                } else { None };
                let sample = input_sample(input, pts, duration, device, &mut imports, &active, &wake, &mut peaks,
                    #[cfg(all(test, feature = "dev-log"))] prepared)?;
                #[cfg(all(test, feature = "dev-log"))]
                if let Some(probe) = owner.mf_probe() { probe.attached(&sample, Arc::strong_count(&active) - 1); }
                #[cfg(all(test, feature = "dev-log"))]
                owner.fixture_attached(&sample, Arc::strong_count(&active) - 1);
                if force_idr {
                    codec_value(&codec, &CODECAPI_AVEncVideoForceKeyFrame, 1, "Request a boundary IDR")
                        .map_err(|error| error.with_kind(ProbeKind::EncoderStream))?;
                }
                // Import and key-frame configuration can both block. Recheck
                // the held source after both, immediately before native submission.
                if owner.withdraw_pending(pts)? { continue; }
                #[cfg(all(test, feature = "dev-log"))]
                let began = owner.mf_probe().map(|_| Instant::now());
                #[cfg(feature = "dev-log")]
                let before_input = (timing.is_some() || cfg!(test)).then(Instant::now);
                #[cfg(test)]
                if asynchronous {
                    peak = peak.max(stream.requested);
                    assert_eq!(accepted_requests, discarded_requests + stream.submitted + stream.requested as usize);
                }
                let submission = crate::platform::windows::trace_result!(MftInput, [0; 3], {
                    const SUBMIT: &str = "Submit an NV12 frame to the encoder";
                    #[cfg(test)]
                    if owner.fixture_reject_input(pts) {
                        return mft(Err(win_core::Error::from_hresult(MF_E_NOTACCEPTING)), SUBMIT);
                    }
                    mft(unsafe { encoder.ProcessInput(0, &sample, 0) }, SUBMIT)
                });
                #[cfg(test)]
                if let Err(error) = &submission {
                    eprintln!("MF_REJECT pts={pts} submitted={} requested={} outstanding={} need={need_input} accepted={accepted_requests} discarded={discarded_requests} peak_before_input={peak} output={have_output} drains={drains} error={error}",
                        stream.submitted, stream.requested, stream.outstanding);
                }
                submission?;
                #[cfg(all(test, feature = "dev-log"))]
                owner.fixture_input(before_input.unwrap());
                #[cfg(all(test, feature = "dev-log"))]
                if let Some(start) = began { owner.mf_probe().unwrap().submitted(start); }
                #[cfg(feature = "dev-log")]
                if let (Some((frame, ready)), Some(at)) = (timing, before_input) {
                    use super::video_diagnostics::{Stage, owner_record_at};
                    let stage = if Weak::ptr_eq(&last_input, &frame) { Stage::RepeatToInput } else { Stage::ReadyToInput };
                    owner_record_at(stage, at.saturating_duration_since(ready), owner.input_id(pts), at);
                    last_input = frame;
                }
                stream.submitted += 1;
                stream.outstanding += 1;
                #[cfg(feature = "dev-log")]
                { peaks.outstanding = peaks.outstanding.max(stream.outstanding); }
                stream.requested = stream.requested.saturating_sub(1);
                stream.activity = Instant::now();
                sync_output = events.is_none();
                continue;
            }
            wait_for_codec(owner, &stream, &wake, slot_deadline, &mut events)?;
        }
        #[cfg(test)]
        {
            eprintln!("PERF_LAST phase=codec_events async={asynchronous} submitted={} turns={turns} need_input={need_input} have_output={have_output} drain_complete={drains}", stream.submitted);
            if asynchronous {
                assert_eq!(accepted_requests, discarded_requests + stream.submitted + stream.requested as usize);
                eprintln!("MF_BALANCE accepted={accepted_requests} discarded={discarded_requests} unused={} peak_before_input={peak} outstanding={}", stream.requested, stream.outstanding);
                assert_eq!(drains, prefix_drains + 1);
                assert!(need_input >= stream.submitted as u64);
            }
        }
        Ok(stream.submitted)
    })();
    if result.is_err() {
        let _ = message(encoder, MFT_MESSAGE_COMMAND_FLUSH);
    }
    let ended = message(encoder, MFT_MESSAGE_NOTIFY_END_STREAMING);
    result.and_then(|count| ended.map(|()| count))
}

fn input_sample(
    input: Input, pts: i64, duration: i64, device: Option<&ID3D11Device>,
    imports: &mut Vec<(Weak<ID3D11Texture2D>, ID3D11Texture2D)>, active: &Arc<()>, wake: &Arc<channel::Wake>, _peaks: &mut ResourcePeaks,
    #[cfg(all(test, feature = "dev-log"))] prepared: Option<mf_input::Prepared>,
) -> Result<IMFSample, ProbeError> {
    #[cfg(all(test, feature = "dev-log"))]
    let stamp = prepared.as_ref().map(|frame| frame.stamp.clone());
    let mut submission = None;
    let buffer = match &input {
        #[cfg(all(test, feature = "dev-log"))]
        Input::Memory(_) if prepared.is_some() => prepared.unwrap().buffer.expect("M1-M5 comparison buffer"),
        Input::Texture(texture) => {
            let device = device.ok_or_else(|| unavailable("The hardware H.264 device is unavailable"))?;
            let imported = open_surface(device, texture, imports)?;
            let buffer = mf::surface(&ID3D11Texture2D::IID, &imported)?;
            let layout: IMF2DBuffer = stage(buffer.cast(), "Get the NV12 surface layout")?;
            let length = stage(unsafe { layout.GetContiguousLength() }, "Read the NV12 surface size")?;
            stage(unsafe { buffer.SetCurrentLength(length) }, "Set the NV12 surface size")?;
            #[cfg(feature = "dev-log")]
            { _peaks.input_bytes = _peaks.input_bytes.max(length); }
            buffer
        }
        Input::Nv12(frame) => {
            let (view, lease) = frame.submission()?;
            submission = Some(lease);
            #[cfg(feature = "dev-log")]
            { _peaks.input_bytes = _peaks.input_bytes.max(frame.length); }
            view
        }
        Input::Memory(bytes) => {
            let length = u32::try_from(bytes.len()).map_err(|_| unavailable("The NV12 input is too large"))?;
            #[cfg(feature = "dev-log")]
            { _peaks.input_bytes = _peaks.input_bytes.max(length); }
            let buffer = mf::buffer(length, 0)?;
            write_buffer(&buffer, length, |memory| memory.copy_from_slice(bytes))?;
            buffer
        }
    };
    let tracked = mf::tracked_sample()?;
    let sample: IMFSample = stage(tracked.cast(), "Get the tracked NV12 sample")?;
    stage(unsafe { sample.AddBuffer(&buffer) }, "Attach the NV12 buffer to the sample")?;
    stage(unsafe { sample.SetSampleTime(pts) }, "Set the sample timestamp")?;
    stage(unsafe { sample.SetSampleDuration(duration) }, "Set the sample duration")?;
    // The encoder owns one reference. Each retained sample owns one more.
    #[cfg(feature = "dev-log")]
    { _peaks.leases = _peaks.leases.max(Arc::strong_count(active)); }
    let release: IMFAsyncCallback = ReleaseInput {
        _lease: SampleLease { _input: input, _active: Arc::clone(active),
            _submission: submission },
        _released: Released(wake.clone()),
        #[cfg(all(test, feature = "dev-log"))] stamp,
    }.into();
    stage(unsafe { tracked.SetAllocator(&release, None) }, "Register the NV12 sample release callback")?;
    Ok(sample)
}

/// Keep the final reference to a real tracked sample past the producer's release.
#[cfg(test)]
pub(super) fn check_delayed_sample_release() {
    let bytes: Arc<[u8]> = vec![0_u8; 16 * 16 * 3 / 2].into();
    let retained = Arc::downgrade(&bytes);
    let active = Arc::new(());
    let wake = Arc::<channel::Wake>::default();
    wake.bind();
    let sample = input_sample(Input::Memory(bytes), 0, 333_333, None, &mut Vec::new(),
        &active, &wake, &mut ResourcePeaks::default(), #[cfg(feature = "dev-log")] None).unwrap_or_else(|e| panic!("{e}"));
    let delayed = sample.clone();
    drop(sample);
    assert_eq!(Arc::strong_count(&active), 2);
    assert!(retained.upgrade().is_some());
    let start = Instant::now();
    drop(delayed);
    // The wake itself must arrive after the lease is dropped. A timeout
    // followed by a successful count check would mask a missing notification.
    while !wake.take() {
        assert!(start.elapsed() < PROGRESS_TIMEOUT, "missing MF release wake");
        wake.wait(Some(start + PROGRESS_TIMEOUT));
    }
    assert_eq!(Arc::strong_count(&active), 1);
    assert_eq!(retained.strong_count(), 0);
    println!("PERF_LAST phase=mf_sample_release retained=true active=0 release_us={}", start.elapsed().as_micros());
}

fn open_surface(
    device: &ID3D11Device, texture: &Arc<ID3D11Texture2D>,
    imports: &mut Vec<(Weak<ID3D11Texture2D>, ID3D11Texture2D)>,
) -> Result<ID3D11Texture2D, ProbeError> {
    imports.retain(|(owner, _)| owner.strong_count() > 0);
    let source = Arc::downgrade(texture);
    if let Some((_, imported)) = imports.iter().find(|(owner, _)| owner.ptr_eq(&source)) {
        return Ok(imported.clone());
    }
    let resource: IDXGIResource = stage(texture.cast(), "Get the shared NV12 surface")?;
    let handle = stage(unsafe { resource.GetSharedHandle() }, "Get the shared NV12 handle")?;
    // This is the legacy DXGI resource handle, not a file or kernel handle.
    // The capture fence and a sample lease prevent access during a write.
    let mut imported = None;
    stage(unsafe { device.OpenSharedResource(handle, &mut imported) }, "Open the NV12 surface on the encoder device")?;
    let imported: ID3D11Texture2D = imported.ok_or_else(|| unavailable("The encoder did not receive its shared NV12 surface"))?;
    imports.push((source, imported.clone()));
    Ok(imported)
}

struct SampleLease {
    _input: Input,
    _active: Arc<()>,
    _submission: Option<Arc<()>>,
}

pub(super) fn write_buffer(
    buffer: &IMFMediaBuffer, length: u32, fill: impl FnOnce(&mut [u8]),
) -> Result<(), ProbeError> {
    let mut data = std::ptr::null_mut();
    let mut capacity = 0;
    stage(unsafe { buffer.Lock(&mut data, Some(&mut capacity), None) }, "Lock the encoder buffer")?;
    let valid = !data.is_null() && capacity >= length && length as usize <= isize::MAX as usize;
    if valid {
        // The buffer owns the locked writable allocation.
        fill(unsafe { std::slice::from_raw_parts_mut(data, length as usize) });
    }
    stage(unsafe { buffer.Unlock() }, "Unlock the encoder buffer")?;
    if !valid {
        return Err(unavailable("The Media Foundation buffer is smaller than requested"));
    }
    stage(unsafe { buffer.SetCurrentLength(length) }, "Set the encoder buffer size")
}

// Fields drop in declaration order. Wake after both the sample count and
// the NV12 submission lease are released, never from inside Invoke.
struct Released(Arc<channel::Wake>);
impl Drop for Released {
    fn drop(&mut self) { self.0.publish(); }
}

#[implement(IMFAsyncCallback)]
struct ReleaseInput {
    _lease: SampleLease,
    _released: Released,
    #[cfg(all(test, feature = "dev-log"))] stamp: Option<mf_input::Stamp>,
}

impl IMFAsyncCallback_Impl for ReleaseInput_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> win_core::Result<()> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }

    fn Invoke(&self, _: Ref<'_, IMFAsyncResult>) -> win_core::Result<()> {
        #[cfg(all(test, feature = "dev-log"))]
        if let Some(stamp) = &self.stamp { let _ = stamp.set(Instant::now()); }
        // The last COM reference releases the input and its occupancy count.
        Ok(())
    }
}

// Only errors from the transform itself carry this kind. In particular,
// owner callbacks, input preparation and MP4 writes keep their own errors.
fn mft<T>(result: win_core::Result<T>, operation: &'static str) -> Result<T, ProbeError> {
    stage(result, operation).map_err(|error| error.with_kind(ProbeKind::EncoderStream))
}

fn message(encoder: &IMFTransform, message: MFT_MESSAGE_TYPE) -> Result<(), ProbeError> {
    mft(unsafe { encoder.ProcessMessage(message, 0) }, "Control the H.264 encoder stream")
}

fn allocate_sample(size: u32, alignment: u32, _peaks: &mut ResourcePeaks) -> Result<(IMFSample, IMFMediaBuffer), ProbeError> {
    if size == 0 || size > MAX_OUTPUT_BUFFER_BYTES {
        return Err(unavailable("The H.264 output buffer contract is outside the supported bounds"));
    }
    #[cfg(feature = "dev-log")]
    { _peaks.output_capacity = _peaks.output_capacity.max(size); }
    let sample = mf::sample()?;
    let buffer = mf::buffer(size, alignment)?;
    stage(unsafe { sample.AddBuffer(&buffer) }, "Attach the H.264 output buffer")?;
    Ok((sample, buffer))
}

#[test]
fn rejects_invalid_caller_buffer_sizes_before_allocation() {
    let mut peaks = ResourcePeaks::default();
    for size in [0, MAX_OUTPUT_BUFFER_BYTES + 1, u32::MAX] {
        assert!(allocate_sample(size, 0, &mut peaks).is_err());
    }
}

enum Output {
    Sample(IMFSample),
    Empty,
    NeedInput,
}

fn read_output(
    encoder: &IMFTransform, output_buffer: &mut Option<(IMFSample, IMFMediaBuffer)>, _peaks: &mut ResourcePeaks,
) -> Result<Output, ProbeError> {
        crate::platform::windows::trace_result!(MftOutput, [0; 3], {
    // The sync software MFT writes into caller buffers. Use a fresh sample
    // because the previous one may still be retained by the MP4 sink.
    let mut output = MFT_OUTPUT_DATA_BUFFER::default();
    if let Some((sample, buffer)) = output_buffer {
        stage(unsafe { buffer.SetCurrentLength(0) }, "Reset the H.264 output buffer")?;
        output.pSample = ManuallyDrop::new(Some(sample.clone()));
    }
    let mut status = 0;
    let result = unsafe { encoder.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status) };
    let sample = ManuallyDrop::into_inner(output.pSample);
    drop(ManuallyDrop::into_inner(output.pEvents));
    match result {
        Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Output::NeedInput),
        result => mft(result, "Read encoded H.264 output")?,
    }
    let Some(sample) = sample else { return Ok(Output::Empty) };
    let length = stage(unsafe { sample.GetTotalLength() }, "Read the H.264 sample size")?;
    #[cfg(feature = "dev-log")]
    { _peaks.output_bytes = _peaks.output_bytes.max(length); }
    if length == 0 {
        return Ok(Output::Empty);
    }
    if output_buffer.is_some() {
        let info = mft(unsafe { encoder.GetOutputStreamInfo(0) }, "Read the H.264 output buffer contract")?;
        *output_buffer = Some(allocate_sample(info.cbSize, info.cbAlignment.saturating_sub(1), _peaks)?);
    }
    Ok(Output::Sample(sample))

        })
    }

#[cfg(test)]
mod event_wait_tests {
    use super::*;

    #[test]
    fn r17_codec_idle_slot_and_stop_deadlines() {
        let start = Instant::now();
        let mut stream = Stream { activity: start, submitted: 0, draining: false, prefix_drain: false,
            requested: 0, outstanding: 0, pending: None };
        assert_eq!(stream.deadline(None, None), None);
        for fps in [15, 30, 60] {
            let slot = start + Duration::from_micros(1_000_000 / fps);
            let stop = start + Duration::from_millis(5);
            assert_eq!(stream.deadline(Some(slot), None), Some(slot));
            assert_eq!(stream.deadline(Some(slot), Some(stop)), Some(stop));
        }
        stream.requested = 1;
        assert_eq!(stream.deadline(None, None), None);
        stream.outstanding = 1;
        assert_eq!(stream.deadline(None, None), Some(start + PROGRESS_TIMEOUT));
        stream.outstanding = 0;
        stream.draining = true;
        assert_eq!(stream.deadline(None, None), Some(start + PROGRESS_TIMEOUT));
    }

    #[test]
    fn r17_codec_pending_picture_keeps_original_deadline() {
        let start = Instant::now();
        let picture = Picture { input: Input::Memory(Arc::from(vec![0u8; 6])), pts: 0, duration: 1, force_idr: false };
        let stream = Stream { activity: start + Duration::from_secs(1), submitted: 1, draining: false,
            prefix_drain: false, requested: 0, outstanding: 1, pending: Some((picture, start)) };
        assert_eq!(stream.deadline(None, None), Some(start + PROGRESS_TIMEOUT));
    }

    // Use the real software transform and record loop. With no submitted
    // pictures there are no MF completions to disguise an idle poll.
    struct Idle {
        wake: Arc<channel::Wake>,
        entered: Option<std::sync::mpsc::Sender<()>>,
        control: std::sync::mpsc::Receiver<Instant>,
        end: Option<Instant>,
        passes: usize,
        reaction: Option<Duration>,
    }

    impl EncodeOwner for Idle {
        fn codec_wake(&self) -> Arc<channel::Wake> { self.wake.clone() }
        fn observe_admission(&mut self) -> Result<bool, ProbeError> { Ok(false) }
        fn next_frame(&mut self) -> Result<Next, ProbeError> {
            self.passes += 1;
            if self.end.is_none() && self.entered.is_none() { self.end = Some(Instant::now() + Duration::from_millis(100)); }
            if let Some(tx) = self.entered.take() {
                self.end = Some(Instant::now() + Duration::from_secs(2));
                tx.send(()).unwrap();
            }
            if let Ok(at) = self.control.try_recv() {
                self.reaction = Some(at.elapsed());
                return Ok(Next::End);
            }
            let end = self.end.unwrap();
            if Instant::now() >= end { return Ok(Next::End); }
            Ok(Next::Wait(Some(end)))
        }
        fn prefix_drained(&mut self) -> Result<(), ProbeError> { unreachable!() }
        fn output(&mut self, _: &IMFTransform, _: &IMFSample) -> Result<usize, ProbeError> { unreachable!() }
    }

    #[test]
    #[ignore = "Windows Media Foundation software encoder and real wake"]
    fn r17_codec_idle_native_control() {
        let _apt = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let _mf = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        for control in [false, true] {
            let encoder = super::super::encoder::for_repair([1920, 1080], 15).unwrap_or_else(|e| panic!("{e}"));
            let wake = Arc::<channel::Wake>::default();
            let (start, started) = std::sync::mpsc::channel();
            let (send, receive) = std::sync::mpsc::channel();
            let mut idle = Idle { wake: wake.clone(), entered: control.then_some(start), control: receive,
                end: None, passes: 0, reaction: None };
            let elapsed = std::thread::scope(|scope| {
                if control {
                    scope.spawn(move || {
                        if started.recv_timeout(PROGRESS_TIMEOUT).is_ok() {
                            std::thread::sleep(Duration::from_millis(80));
                            send.send(Instant::now()).unwrap();
                            wake.publish();
                        }
                    });
                }
                let began = Instant::now();
                let count = record(&encoder, &mut idle).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(count, 0);
                began.elapsed()
            });
            let ended = Instant::now();
            encoder.finish().unwrap_or_else(|e| panic!("{e}"));
            eprintln!("PERF_LAST phase=codec_idle scope=wall control={control} passes={} elapsed_us={} reaction_us={:?}",
                idle.passes, elapsed.as_micros(), idle.reaction.map(|t| t.as_micros()));
            assert!((2..=8).contains(&idle.passes), "unexpected idle service count");
            if control {
                assert!(idle.reaction.is_some() && ended < idle.end.unwrap(), "control missed the wait");
            } else {
                assert!(elapsed >= Duration::from_millis(100));
            }
        }
    }
}
