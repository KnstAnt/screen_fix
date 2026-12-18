//! M6 exercises the synchronous software stream with one immutable M4 allocation.
//! The fixture never obtains another picture while Stream still owns the repeat.
use super::*;
use crate::{platform::windows::{h264, mp4, still_png::FinishResult}, protocol::SegmentId};
use std::{path::PathBuf, sync::mpsc};

fn ticks(i: usize) -> i64 { i as i64 * 10_000_000 / 15 }

#[derive(Default)]
pub(super) struct Gate {
    case: &'static str,
    held: Option<IMFSample>,
    since: Option<Instant>,
    waiting: Option<(i64, Instant)>,
    waits: Vec<(i64, Duration)>,
    polls: usize,
    current_polls: usize,
    max_polls: usize,
    need_input: usize,
    peak: usize,
    pub(super) stop: bool,
    pub(super) withdraw: Option<i64>,
    rotation: Option<Rotation>,
}

impl Gate {
    pub(super) fn paced(&self) -> bool { self.case == "M6.2" }

    pub(super) fn blocked(&mut self, pts: i64) {
        let (prior, _) = self.waiting.get_or_insert_with(|| (pts, Instant::now()));
        assert_eq!(*prior, pts, "pending repeat changed before release");
    }

    fn resumed(&mut self, pts: i64) {
        if let Some((prior, start)) = self.waiting.take() {
            assert_eq!(prior, pts);
            self.waits.push((pts, start.elapsed()));
        }
        self.current_polls = 0;
    }

    pub(super) fn attach(&mut self, i: usize, sample: &IMFSample, active: usize) {
        self.resumed(ticks(i));
        self.peak = self.peak.max(active);
        if matches!((self.case, i), ("M6.4", 0) | ("M6.5", 28) | ("M6.6", 14 | 18) | ("M7", 8 | 14 | 18)) {
            assert!(self.held.replace(sample.clone()).is_none());
        }
    }

    pub(super) fn submitted(&mut self) {
        if self.held.is_some() { self.since = Some(Instant::now()); }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.since.map(|at| at + Duration::from_millis(80))
    }

    pub(super) fn observe(&mut self) {
        if let Some((pts, _)) = self.waiting {
            match self.case {
                "M6.5" if pts == ticks(29) => self.withdraw = Some(pts),
                "M7" if pts == ticks(9) => self.withdraw = Some(pts),
                "M6.6" | "M7" if pts == ticks(19) => self.stop = true,
                _ => {}
            }
        }
        // No dependency on another submission, output, or pending picture.
        if self.deadline().is_some_and(|at| Instant::now() >= at) {
            self.held = None;
            self.since = None;
        }
    }

    pub(super) fn output(&mut self, i: usize, transform: &IMFTransform, sample: &IMFSample) -> Result<(), ProbeError> {
        if let Some(rotation) = &mut self.rotation { rotation.write(i, transform, sample)?; }
        Ok(())
    }
}

impl Probe {
    pub(in crate::platform::windows::encode) fn busy(&self) -> bool {
        self.gate.is_some() && self.shared.as_ref().unwrap().buffer.busy()
    }

    pub(in crate::platform::windows::encode) fn output_poll(&mut self, need: bool) {
        let g = self.gate.as_mut().unwrap();
        g.polls += 1;
        g.current_polls += 1;
        g.max_polls = g.max_polls.max(g.current_polls);
        g.need_input += usize::from(need);
    }


}

pub(super) fn execute<T: EncodeOwner>(transform: &IMFTransform, run: &mut Run<T>) -> Result<(), ProbeError> {
    let codec: ICodecAPI = stage(transform.cast(), "Read configured M6 controls")?;
    let latency = unsafe { codec.GetValue(&CODECAPI_AVLowLatencyMode) }.ok()
        .and_then(|v| bool::try_from(&v).ok());
    let width = run.probe.width;
    let case = run.probe.gate.as_ref().unwrap().case;
    println!("PERF_MF_M6_CONFIG {}", json!({"case":"M6.1","run":case,"width":width,"low_latency":latency}));
    drop(codec);
    let result = record(transform, None, run);
    let g = run.probe.gate.as_ref().unwrap();
    if result.is_err() {
        println!("PERF_MF_M6_ERROR {}", json!({"case":case,"width":width,"output":run.received,
            "pending_pts":g.waiting.map(|v|v.0),"pending_us":g.waiting.map(|v|v.1.elapsed().as_micros()),
            "busy":run.probe.busy(),"polls_busy":g.polls,"max_polls_per_lease":g.max_polls,"need_input_busy":g.need_input,
            "submitted":run.probe.shared.as_ref().unwrap().submitted,"peak_leases":g.peak}));
    }
    let submitted = result?;
    if submitted != run.received { return Err(unavailable("M6 output count mismatch")); }
    Ok(())
}

pub(super) fn finish(probe: &mut Probe, received: usize, wake: &channel::Wake) -> Result<(), ProbeError> {
    let start = Instant::now();
    while probe.busy() || probe.rows.iter().any(|r| r.stamp.get().is_none()) {
        if start.elapsed() >= PROGRESS_TIMEOUT { return Err(unavailable("M6 release deadline")); }
        if !wake.take() { wake.wait(Some(start + PROGRESS_TIMEOUT)); }
    }
    let g = probe.gate.as_mut().unwrap();
    let shared = probe.shared.as_ref().unwrap();
    shared.buffer.verify(&shared.source);
    let expected = match g.case { "M6.5" => 29, "M6.6" => 20, _ => 30 };
    let required: &[usize] = match g.case { "M6.4" => &[1], "M6.5" => &[29], "M6.6" => &[15,19], _ => &[] };
    let mut waits: Vec<_> = g.waits.iter().map(|w| w.1.as_micros()).collect();
    waits.sort_unstable();
    let segments = if let Some(rotation) = g.rotation.as_mut() {
        rotation.complete()?
    } else { Vec::new() };
    let direct: Vec<_> = probe.rows.iter().filter(|r| r.process.is_some()).collect();
    if direct.is_empty() { return Err(unavailable("M6 submitted no samples")); }
    println!("PERF_MF_M6 {}", json!({"case":g.case,"width":probe.width,
        "submitted":shared.submitted,"output":received,"released":probe.rows.len(),
        "withdrawn":usize::from(probe.withdrawn),"stop":g.stop,"segments":segments,
        "fallback":shared.fallbacks,"reuse_after_release":shared.reused,"peak_leases":g.peak,
        "pending":waits.len(),"pending_us_total":waits.iter().sum::<u128>(),
        "pending_us_max":waits.last().copied().unwrap_or(0),"polls_busy":g.polls,"max_polls_per_lease":g.max_polls,
        "need_input_busy":g.need_input,"prepare_ns":distribution(&direct, |r|r.attached.unwrap()-r.start)}));
    if received != expected || shared.submitted != expected || shared.reused + 1 != expected
        || shared.fallbacks != 0 || g.peak != 1 || g.waiting.is_some()
        || probe.rows.len() != expected + usize::from(g.case == "M6.5")
        || probe.withdrawn != (g.case == "M6.5") || g.stop != (g.case == "M6.6")
        || probe.rows.iter().enumerate().any(|(i,r)| r.mode != 3 || r.process.is_some() != (i < expected))
        || required.iter().any(|&i| !g.waits.iter().any(|w| w.0 == ticks(i))) {
        return Err(unavailable("M6 repeat, pending or ownership invariant failed"));
    }
    Ok(())
}

// The fixture pumps the existing PNG finish port after both parts are queued.
// No live controller, PNG workload or additional worker is needed.
struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

struct Rotation {
    size: [u32; 2],
    headers: h264::Headers,
    mux: Option<mp4::Recording>,
    port: mp4::handoff::VideoPort,
    png: mp4::handoff::Receiver,
    reply: mpsc::Sender<FinishResult>,
    results: mpsc::Receiver<FinishResult>,
    dir: Directory,
}

// Shared test muxer: the short retention probes and the paced joint feed
// use the same SPS/PPS, IDR and local timestamp handling.
pub(in crate::platform::windows) fn write_sample(headers: &mut h264::Headers, mux: &mut Option<mp4::Recording>,
    path: &std::path::Path, local: usize, pts: i64, duration: i64,
    transform: &IMFTransform, sample: &IMFSample) -> Result<(), ProbeError> {
    let media = if local == 0 {
        let media = stage(unsafe { transform.GetOutputCurrentType(0) }, "Read fixture media type")?;
        headers.read_media_type(&media)?;
        Some(media)
    } else { None };
    let picture = headers.inspect(sample)?;
    if picture.b_slice { return Err(unavailable("Unexpected H.264 B picture")); }
    if let Some(media) = media {
        let sequence = headers.segment_header(&picture)?;
        encoder::signal_color(&media)?;
        stage(unsafe { media.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &sequence) }, "Set fixture SPS/PPS")?;
        *mux = Some(mp4::Recording::open(&media, path)?);
    }
    stage(unsafe { sample.SetSampleTime(pts) }, "Set fixture local PTS")?;
    stage(unsafe { sample.SetSampleDuration(duration) }, "Set fixture duration")?;
    stage(unsafe { sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, pts as u64) }, "Set fixture DTS")?;
    stage(unsafe { sample.SetUINT32(&MFSampleExtension_CleanPoint, u32::from(picture.idr)) }, "Set fixture IDR")?;
    mux.as_ref().unwrap().write(sample)?;
    Ok(())
}

impl Rotation {
    fn open(size: [u32; 2]) -> Result<Self, ProbeError> {
        let (sender, png) = mp4::handoff::open(Default::default())?;
        let port = sender.bind()?;
        let (reply, results) = mpsc::channel();
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-m6-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Ok(Self { size, headers: Default::default(), mux: None, port, png, reply, results, dir: Directory(path) })
    }

    fn write(&mut self, i: usize, transform: &IMFTransform, sample: &IMFSample) -> Result<(), ProbeError> {
        let local = i % 15;
        write_sample(&mut self.headers, &mut self.mux, &self.dir.0.join(format!("{i}.mp4")),
            local, ticks(local), ticks(local+1)-ticks(local), transform, sample)?;
        if i == 14 { self.queue(1, 15); }
        Ok(())
    }

    fn queue(&mut self, n: u32, count: usize) {
        let expected = (0..count).map(|i| (ticks(i), ticks(i+1)-ticks(i))).collect();
        let job = self.mux.take().unwrap().into_finish_job(SegmentId(n), expected, self.size, [0,0,n.into()]);
        self.port.fixture(job, self.reply.clone());
    }

    fn complete(&mut self) -> Result<Vec<usize>, ProbeError> {
        let mut lengths = Vec::new();
        self.queue(2, 5);
        for (n, count) in [(1,15),(2,5)] {
            self.png.service(|| None, None, 0);
            let part = self.results.try_recv().map_err(|_| unavailable("No M6 finish reply"))??
                .ok_or_else(|| unavailable("M6 finish cancelled"))?;
            assert_eq!(part.segment, SegmentId(n));
            let verified = part.for_recording(|| None)?.ok_or_else(|| unavailable("M6 verification cancelled"))?;
            let published = verified.publish(|| None)?.ok_or_else(|| unavailable("M6 publication cancelled"))?;
            assert_eq!(published.local_end_100ns, ticks(count));
            assert!(published.bytes > 0);
            assert_eq!(published.timing.len(), count);
            lengths.push(published.timing.len());
        }
        Ok(lengths)
    }
}

#[test]
#[ignore = "Windows MF one-buffer pending repeats, withdrawal, segment rotation and Stop"]
fn mf_nv12_pending_comparison() {
    let _mta = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _runtime = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    let mut failures = 0;
    for size in [[1920,1080], [3840,2160]] {
        let source = handoff::pattern(size);
        for case in ["M6.2","M6.3","M6.4","M6.5","M6.6"] {
            let buffer = handoff::handoff(size, &source, false, true);
            let shared = SharedInput { buffer, source: source.clone(), forced: false, wrapped: true,
                last: None, submitted: 0, fallbacks: 0, reused: 0 };
            let rotation = if case == "M6.6" { Some(Rotation::open(size).unwrap_or_else(|e| panic!("{e}"))) } else { None };
            let gate = Gate { case, rotation, ..Default::default() };
            if let Err(e) = run_case(size, 0, true, Some(shared), Some(gate)) {
                failures += 1;
                eprintln!("M6 width={} case={case} failed: {e}", size[0]);
            }
        }
    }
    assert_eq!(failures, 0, "M6 failed cases");
}

// M7 supplies only the fixture schedule. Input preparation, lease exclusion,
// callback retirement and ProcessInput run without the M1-M6 input probe.
struct NativeRun<T, F> {
    wake: Arc<channel::Wake>,
    check: T,
    next: F,
    current: Option<Input>,
    ready: Option<Instant>,
    gate: Gate,
    sent: usize,
    received: usize,
    withdrawn: bool,
    fresh_us: Vec<u128>,
    repeated: usize,
    watches: Vec<Weak<nv12::Frame>>,
}

impl<T: EncodeOwner, F: FnMut() -> (Input, Instant)> EncodeOwner for NativeRun<T,F> {
    fn codec_wake(&self) -> Arc<channel::Wake> { self.wake.clone() }
    fn owner_deadline(&mut self) -> Option<Instant> { self.gate.deadline() }
    fn observe_admission(&mut self) -> Result<bool, ProbeError> {
        self.gate.observe();
        Ok(false)
    }
    fn prefix_drained(&mut self) -> Result<(), ProbeError> { Ok(()) }
    fn next_frame(&mut self) -> Result<Next, ProbeError> {
        let i = self.sent;
        if self.gate.stop || i == 30 { return Ok(Next::End); }
        if self.gate.case != "M7" || i % 2 == 0 || (i == 9 && self.withdrawn) {
            let (input, ready) = (self.next)();
            match &input {
                Input::Nv12(frame) if self.gate.case != "C4" => self.watches.push(Arc::downgrade(frame)),
                Input::Memory(_) if self.gate.case == "C4" => {}
                _ => panic!("unexpected allocation in M7"),
            }
            self.ready = Some(ready);
            self.current = Some(input);
        }
        self.sent += 1;
        Ok(Next::Frame(Picture { input: self.current.clone().unwrap(), pts: ticks(i),
            duration: ticks(i + 1) - ticks(i), force_idr: i == 15 }))
    }
    fn fixture_busy(&mut self, pts: i64) { self.gate.blocked(pts); }
    fn fixture_attached(&mut self, sample: &IMFSample, active: usize) {
        if self.gate.case == "M7" { self.gate.attach(self.sent - 1, sample, active); }
    }
    fn withdraw_pending(&mut self, pts: i64) -> Result<bool, ProbeError> {
        if self.gate.withdraw == Some(pts) {
            self.gate.withdraw = None;
            self.withdrawn = true;
            self.sent -= 1;
            return Ok(true);
        }
        Ok(false)
    }
    fn fixture_input(&mut self, at: Instant) {
        self.gate.submitted();
        if let Some(ready) = self.ready.take() {
            self.fresh_us.push(at.duration_since(ready).as_micros());
        } else { self.repeated += 1; }
    }
    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        let retired = self.check.output(transform, sample)?;
        self.gate.output(self.received, transform, sample)?;
        self.received += retired;
        Ok(retired)
    }
}

pub(in crate::platform::windows) fn run_native(size: [u32;2], case: &'static str,
    next: impl FnMut() -> (Input, Instant)) -> Result<Vec<u128>, ProbeError> {
    let encoder = encoder::for_repair(size, 15)?;
    if case != "C4" {
        let mut info = MFT_INPUT_STREAM_INFO::default();
        stage(unsafe { encoder.transform.GetInputStreamInfo(0, &mut info) }, "Read M7 NV12 input contract")?;
        encoder::check_nv12_contract(&info, size[0] * (size[1] + size[1] / 2))?;
    }
    // Only Check::output is used. It must not pin the first real frame.
    let (_, check) = encoder::fixture_output_check(encoder.format, Input::Memory(Arc::<[u8]>::from([])));
    let mixed = case == "M7";
    let rotation = if mixed { Some(Rotation::open(size)?) } else { None };
    let mut run = NativeRun { wake: Arc::default(), check, next, current: None, ready: None,
        gate: Gate { case, rotation, ..Default::default() }, sent: 0, received: 0, withdrawn: false,
        fresh_us: Vec::new(), repeated: 0, watches: Vec::new() };
    use crate::platform::windows::video_diagnostics::{self as diag, Stage};
    diag::fixture_begin();
    let result = record(&encoder.transform, None, &mut run);
    let elapsed = |stage| diag::fixture_intervals(stage).into_iter()
        .map(|(start,end)| end.duration_since(start).as_micros()).collect::<Vec<_>>();
    let fresh = elapsed(Stage::ReadyToInput);
    let repeats = elapsed(Stage::RepeatToInput);
    let pending = elapsed(Stage::Nv12Pending);
    diag::fixture_end("mf_native", size[0] as usize, match case { "C4" => 0, "direct" => 1, _ => 2 });
    let submitted = result?;
    if case == "C4" { assert!(fresh.is_empty()); }
    else { assert_eq!(fresh, run.fresh_us, "recording and fixture latencies differ"); }
    assert_eq!(repeats.len(), run.repeated);
    assert_eq!(pending.len(), run.gate.waits.len());
    encoder.finish()?;
    run.current = None;
    let start = Instant::now();
    while run.watches.iter().any(|w| w.strong_count() != 0) {
        if start.elapsed() >= PROGRESS_TIMEOUT { return Err(unavailable("M7 native frame release deadline")); }
        if !run.wake.take() { run.wake.wait(Some(start + PROGRESS_TIMEOUT)); }
    }
    assert_eq!(submitted, run.received);
    assert_eq!(submitted, if mixed { 20 } else { 30 });
    assert_eq!(run.fresh_us.len(), if mixed { 11 } else { 30 });
    assert_eq!(run.repeated, if mixed { 9 } else { 0 });
    let segments = if let Some(rotation) = run.gate.rotation.as_mut() {
        assert!(run.withdrawn && run.gate.stop);
        assert!((1..=MAX_INPUTS).contains(&run.gate.peak));
        for i in [9,15,19] { assert!(run.gate.waits.iter().any(|w| w.0 == ticks(i))); }
        rotation.complete()?
    } else { Vec::new() };
    println!("PERF_MF_M7 {}", json!({"width":size[0],"case":case,"submitted":submitted,
        "output":run.received,"released_native":run.watches.len(),"fresh":run.fresh_us.len(),
        "repeated":run.repeated,"withdrawn":run.withdrawn,"stop":run.gate.stop,
        "pending":pending.len(),"pending_us_max":pending.iter().max().copied().unwrap_or(0),
        "native_fresh":fresh.len(),"native_repeats":repeats.len(),"segments":segments}));
    Ok(run.fresh_us)
}
