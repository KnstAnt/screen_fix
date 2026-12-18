//! Paced joint workload. One accepted observation supplies one picture.
//! The fixture owns the schedule, not the live slot-selection policy.
use super::*;
use crate::platform::windows::{encode, encoder, h264, mp4, stage, still_png::FinishResult};
use windows::Win32::{Graphics::Direct3D11::D3D11_BOX, Media::MediaFoundation::{IMFSample, IMFTransform, MFT_INPUT_STREAM_INFO, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE}};
use std::{collections::VecDeque, path::Path};

const SIZE_4K: [u32; 2] = [3840, 2160];
const RATE: u32 = 15;
pub(super) const BATCH: usize = 30;

// Reuse M7's two uploaded patterns; make every PNG distinct without uploading
// another 32 MiB from the CPU on every tick.
pub(super) fn stamp(owner: &CaptureOwner<'_>, source: &ID3D11Texture2D, id: u32) {
    let area = D3D11_BOX { left: 0, top: 0, front: 0, right: 64, bottom: 64, back: 1 };
    let patch = [0xff00_0000 | id * 0x010101; 64 * 64];
    unsafe { owner.images.native.context().UpdateSubresource(source, 0, Some(&area),
        patch.as_ptr().cast(), 64 * 4, 0); }
}

struct Batch {
    id: SegmentId,
    first: usize,
    frames: Vec<FrameMetadata>,
}

struct Stream<'a> {
    wake: Arc<pipeline::Wake>,
    receive: pipeline::channel::Receiver<video::Observation>,
    end: mpsc::Receiver<()>,
    root: &'a Path,
    port: mp4::handoff::VideoPort,
    reply: mpsc::Sender<FinishResult>,
    results: mpsc::Receiver<FinishResult>,
    publish: &'a mut dyn FnMut(Batch, mp4::Published) -> Result<(), ProbeError>,
    headers: h264::Headers,
    mux: Option<mp4::Recording>,
    clock: slots::Timeline,
    inputs: VecDeque<FrameMetadata>,
    current: Vec<FrameMetadata>,
    closing: VecDeque<Batch>,
    submitted: usize,
    output: usize,
    registered: usize,
    bytes: u64,
    lengths: Vec<usize>,
}

fn segment_path(root: &Path, id: SegmentId) -> std::path::PathBuf {
    root.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: id }.relative_uri())
}

impl Stream<'_> {
    fn queue(&mut self) -> Result<(), ProbeError> {
        let Some(mux) = self.mux.take() else { return Ok(()) };
        let frames = std::mem::take(&mut self.current);
        let first = self.output - frames.len();
        let id = SegmentId((first / BATCH + 1) as u32);
        let mut expected = Vec::with_capacity(frames.len());
        for i in 0..frames.len() {
            let slot = self.clock.slot(i as u64)?;
            expected.push((slot.pts()?, slot.duration(None)?));
        }
        let job = mux.into_finish_job(id, expected, SIZE_4K, [1, 1, id.0.into()]);
        self.closing.push_back(Batch { id, first, frames });
        self.port.fixture(job, self.reply.clone());
        Ok(())
    }

    fn collect(&mut self, drain: bool) -> Result<(), ProbeError> {
        while !self.closing.is_empty() {
            let reply = if drain {
                self.results.recv_timeout(Duration::from_secs(300))
                    .map_err(|_| unavailable("Joint PNG finalization did not reply"))?
            } else {
                match self.results.try_recv() {
                    Ok(value) => value,
                    Err(TryRecvError::Empty) => break,
                    Err(_) => return Err(unavailable("Joint PNG finalization disconnected")),
                }
            };
            let part = reply?.ok_or_else(|| unavailable("Joint MP4 finalization cancelled"))?;
            let batch = self.closing.pop_front().unwrap();
            assert_eq!(part.segment, batch.id);
            let published = part.for_recording(|| None)?.ok_or_else(|| unavailable("Joint recording cancelled"))?
                .publish(|| None)?.ok_or_else(|| unavailable("Joint publication cancelled"))?;
            assert_eq!(published.timing.len(), batch.frames.len());
            assert_eq!(published.local_end_100ns, self.clock.slot(batch.frames.len() as u64)?.pts()?);
            assert_eq!(fs::metadata(segment_path(self.root, batch.id)).unwrap().len(), published.bytes);
            assert!(published.bytes > 0);
            self.registered += batch.frames.len();
            self.bytes += published.bytes;
            self.lengths.push(batch.frames.len());
            (self.publish)(batch, published)?;
        }
        Ok(())
    }
}

impl encode::EncodeOwner for Stream<'_> {
    fn codec_wake(&self) -> Arc<pipeline::Wake> { self.wake.clone() }
    fn observe_admission(&mut self) -> Result<bool, ProbeError> {
        self.collect(false)?;
        Ok(false)
    }
    fn prefix_drained(&mut self) -> Result<(), ProbeError> { Ok(()) }
    fn next_frame(&mut self) -> Result<encode::Next, ProbeError> {
        // Read stop first so an empty observation cannot race the last send.
        let stopping = !matches!(self.end.try_recv(), Err(TryRecvError::Empty));
        let frame = match self.receive.try_recv() {
            Ok(frame) => frame,
            Err(_) if stopping => return Ok(encode::Next::End),
            Err(concurrent_queue::PopError::Empty) => return Ok(encode::Next::Wait(None)),
            Err(_) => return Err(unavailable("Joint capture disconnected")),
        };
        assert!(!frame.withdrawn);
        assert!(matches!(&frame.input, encode::Input::Nv12(buffer) if buffer.length == 3840 * 2160 * 3 / 2));
        let slot = self.clock.slot(self.submitted as u64)?;
        let force_idr = self.submitted % BATCH == 0;
        self.inputs.push_back(frame.metadata);
        self.submitted += 1;
        Ok(encode::Next::Frame(encode::Picture { input: frame.input, pts: slot.pts()?,
            duration: slot.duration(None)?, force_idr }))
    }
    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        if self.output == 0 {
            use crate::platform::windows::mf::pack;
            let media = stage(unsafe { transform.GetOutputCurrentType(0) }, "Joint output type")?;
            assert_eq!(stage(unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE) }, "Joint output size")?, pack(3840, 2160));
            assert_eq!(stage(unsafe { media.GetUINT64(&MF_MT_FRAME_RATE) }, "Joint output rate")?, pack(RATE, 1));
        }
        let global = self.clock.slot(self.output as u64)?;
        assert_eq!(stage(unsafe { sample.GetSampleTime() }, "Read joint H.264 PTS")?, global.pts()?);
        let local = self.output % BATCH;
        let slot = self.clock.slot(local as u64)?;
        let id = SegmentId((self.output / BATCH + 1) as u32);
        let path = segment_path(self.root, id);
        if local == 0 { fs::create_dir_all(path.parent().unwrap()).unwrap(); }
        encode::mf_input::write_sample(&mut self.headers, &mut self.mux, &path, local,
            slot.pts()?, slot.duration(None)?, transform, sample)?;
        self.current.push(self.inputs.pop_front().expect("H.264 output without input"));
        self.output += 1;
        if self.current.len() == BATCH { self.queue()?; }
        Ok(1)
    }
}

pub(super) fn record(mut live: LiveFixture, receive: pipeline::channel::Receiver<video::Observation>,
    end: mpsc::Receiver<()>, wake: Arc<pipeline::Wake>) -> Result<u64, ProbeError> {
    let port = live.finish.take().unwrap().bind()?;
    let encoder = encoder::for_repair(SIZE_4K, RATE)?;
    let format = encoder.format;
    assert!(encoder.software() && format.encoded == SIZE_4K && format.fps == RATE);
    let mut info = MFT_INPUT_STREAM_INFO::default();
    stage(unsafe { encoder.transform.GetInputStreamInfo(0, &mut info) }, "Joint NV12 input contract")?;
    encoder::check_nv12_contract(&info, 3840 * 2160 * 3 / 2)?;
    let mut inspect = live.handle.fixture_video_reader();
    let mut origin = None;
    let mut publish = |batch: Batch, published: mp4::Published| -> Result<(), ProbeError> {
        let first = &batch.frames[0];
        let timeline = slots::Timeline::new(*origin.get_or_insert(first.source_t_us), RATE)?;
        let mut rows = Vec::with_capacity(batch.frames.len());
        for (i, metadata) in batch.frames.iter().enumerate() {
            let slot = timeline.slot((batch.first + i) as u64)?;
            let mut row = slots::Row::pending(metadata.id.monitor, metadata.admission, slot,
                metadata.recv_t_us, metadata.recv_t_us, Some(slots::Source { metadata, change: None, repeated: false }), Some(false));
            let (pts, duration) = published.timing[i];
            row.verified(batch.id, i as u64, pts, duration);
            rows.push(row);
        }
        let summary = SegmentSummary { monitor: first.id.monitor, segment: batch.id,
            frame_count: rows.len() as u64, common_start_us: timeline.slot(batch.first as u64)?.start,
            local_end_100ns: published.local_end_100ns, published_bytes: Some(published.bytes),
            encoding: Some(SegmentEncoding { admission_epoch: first.admission, first_frame: first.id,
                first_geometry: first.geometry.id.epoch, fps: RATE, software: true,
                configured_peak_bitrate: format.bitrate(), configured_mean_bitrate: format.mean_bitrate(),
                capacity: video::capacity_for(RATE), slot_decision_grace_us: 0, rejected_encoders: Vec::new() }),
            geometry: Geometry { display_id: "joint-fixture".into(), desktop_rect: [0,0,3840,2160],
                source_size: [3840,2160], video_size: [3840,2160], content_rect: None, video_scale: None } };
        live.handle.register_video(&summary, &rows, 0)?;
        check_rows(&summary, &rows, &mut inspect);
        Ok(())
    };
    let (reply, results) = mpsc::channel();
    let mut run = Stream { wake, receive, end, root: &live.root, port, reply, results, publish: &mut publish,
        headers: Default::default(), mux: None, clock: slots::Timeline::new(SessionTimeUs(0), RATE)?,
        inputs: VecDeque::new(), current: Vec::new(), closing: VecDeque::new(), submitted: 0,
        output: 0, registered: 0, bytes: 0, lengths: Vec::new() };
    let submitted = encode::record(&encoder.transform, None, &mut run)?;
    run.queue()?;
    encoder.finish()?;
    run.collect(true)?;
    let fresh = timing::fixture_intervals(Stage::ReadyToInput).len();
    println!("PERF_JOINT_CODEC {}", serde_json::json!({"width":3840,"height":2160,"fps":RATE,
        "submitted":submitted,"output":run.output,"registered":run.registered,"native":fresh,
        "segments":run.lengths,"bytes":run.bytes}));
    assert_eq!(submitted, run.submitted);
    assert_eq!(submitted, run.output);
    assert_eq!(submitted, run.registered);
    assert_eq!(submitted, fresh);
    assert!(run.inputs.is_empty() && run.lengths.len() >= 2);
    Ok(submitted as u64)
}
