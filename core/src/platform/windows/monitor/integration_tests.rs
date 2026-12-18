//! Controlled admission fixtures call the production capture methods. D3D, PNG,
//! journal and completion routing remain real; OS input classification is separate.
use super::*;
use crate::protocol::{ClockOrigin, PhysicalRect, WindowId, ipc::ProcessInstance};
use super::super::{context::identity::WindowProcess, pipeline};
use std::{collections::BTreeMap, num::NonZeroU32};

const SIZE: SizeInt32 = SizeInt32 { Width: 128, Height: 64 };
fn boundary_now(open: Receipt, epoch: AdmissionEpoch) -> Receipt {
    let qpc = clock::qpc().unwrap_or_else(|e| panic!("{e}"));
    let time = open.clock.time(qpc).unwrap_or_else(|e| panic!("{e}"));
    Receipt { qpc, boundary: AdmissionBoundary { qpc, time, epoch }, ..open }
}

fn current(open: Receipt) -> SessionTimeUs { open.clock.time(clock::qpc().unwrap_or_else(|e| panic!("{e}"))).unwrap_or_else(|e| panic!("{e}")) }
fn window() -> WindowProcess {
    WindowProcess { window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 }, thread: NonZeroU32::MIN }
}
fn refresh(owner: &CaptureOwner<'_>, open: Receipt) {
    let received = clock::qpc().unwrap_or_else(|e| panic!("{e}"));
    let now = open.clock.time(received).unwrap();
    let opening = QpcTick(received.0 - open.clock.qpc_frequency.ticks(Duration::from_millis(200)).unwrap());
    if let Some(visit) = owner.frame_policy.current(open.boundary.epoch, now).and_then(|a| a.elevated_visit()) {
        owner.frame_policy.publish_elevated(visit, opening, received, now, open.boundary, open.clock);
    } else { owner.frame_policy.publish(Some(window()), now, open.boundary, false); }
}
fn elevated(owner: &CaptureOwner<'_>, open: Receipt, certificate_age: i64) -> QpcTick {
    use crate::protocol::{FocusGeneration, ipc::elevated::VisitBinding};
    let received = clock::qpc().unwrap_or_else(|e| panic!("{e}"));
    let now = open.clock.time(received).unwrap();
    let opening = QpcTick(received.0 - open.clock.qpc_frequency.ticks(Duration::from_millis(200)).unwrap());
    let visit = VisitBinding { epoch: open.boundary.epoch, source_generation: std::num::NonZeroU64::MIN,
        grant: std::num::NonZeroU64::MIN, witness_revision: 0, foreground: window().into(), focus_generation: FocusGeneration(1),
        focus_revision: 0, resync_revision: std::num::NonZeroU64::MIN };
    owner.frame_policy.publish_elevated(visit, opening, received,
        SessionTimeUs(now.0 - certificate_age), open.boundary, open.clock);
    opening
}

fn authorize(owner: &CaptureOwner<'_>, open: Receipt) {
    let now = current(open).0;
    for offset in [200_000, 160_000, 120_000, 80_000, 40_000, 0] {
        owner.frame_policy.publish(Some(window()), SessionTimeUs(now - offset), open.boundary, offset == 200_000);
    }
}

struct PngGate { observed: Receiver<()>, release: SyncSender<()> }
impl Drop for PngGate { fn drop(&mut self) { let _ = self.release.try_send(()); } }

// Production still messages reach a CPU-owned history, independently of capture.
struct Cpu {
    probes: pipeline::channel::Sender<encoder::Probe>,
    history: super::super::readback_selection::History,
    requests: stills::Requests,
    input: super::super::readback_selection::Inboxes,
}

impl Cpu {
    fn receive(&mut self, owner: &mut CaptureOwner<'_>) {
        self.input.deliver(&mut self.history, owner.media.latest(), owner.worker, owner.frame_policy)
            .unwrap_or_else(|e| panic!("{e}"));
    }

    fn select(&mut self, owner: &mut CaptureOwner<'_>, metadata: &FrameMetadata) -> bool {
        self.receive(owner);
        let (stills, history, _) = self.history.fixture(metadata.id.monitor);
        stills.fixture_try_select(history, metadata)
    }

    fn drained(&mut self) -> bool {
        self.history.fixture(MonitorId(1)).0.drained()
    }

    fn service(&mut self, owner: &mut CaptureOwner<'_>, open: Receipt) {
        owner.readbacks.queue_oldest(&owner.device, &mut owner.images.native).unwrap_or_else(|e| panic!("{e}"));
        self.receive(owner);
        let (stills, history, png) = self.history.fixture(owner.selected.id);
        stills.work(history, &owner.media.latest().bans, png, current(open));
    }

    fn finish_selected(&mut self, owner: &mut CaptureOwner<'_>, cutoff: AdmissionBoundary) {
        let until = Instant::now() + Duration::from_secs(5);
        self.requests.input_progress(SessionTimeUs(cutoff.time.0 + 1), true);
        loop {
            self.receive(owner);
            let next = self.history.step(owner.worker, owner.frame_policy, owner.media.latest(), false,
                Instant::now(), None, owner.input_prefix.latest_limits()).unwrap_or_else(|e| panic!("{e}"));
            if self.history.fixture_resolved(owner.selected.id) { break; }
            assert!(Instant::now() < until, "selected work failed to drain");
            owner.pipeline.as_ref().unwrap().wait(Some(next.map_or(until, |at| at.min(until))));
        }
    }
}

fn with_owner(software: bool, gate_png: bool, test: impl FnOnce(CaptureOwner<'_>, Cpu, Receipt, pipeline::channel::Receiver<video::Observation>, std::sync::Arc<screen_fix_native_observation::wake::WakeEvent>, Option<PngGate>)) {
    let _ = with_owner_options(software, gate_png, false, |owner, cpu, open, receive, controls, gate, _, _| test(owner, cpu, open, receive, controls, gate));
}
struct LiveFixture {
    #[cfg(feature = "dev-log")] finish: Option<super::super::mp4::handoff::Sender>,
    #[cfg(feature = "dev-log")] events: Option<crate::package::journal::JournalIngress>,
    #[cfg(feature = "dev-log")] root: std::path::PathBuf,
    #[cfg(feature = "dev-log")] handle: super::super::live_repair::Handle,
    #[cfg(feature = "dev-log")] disk_gate: Arc<std::sync::Mutex<()>>,
}
struct OwnerResult {
    #[cfg(feature = "dev-log")] published: Vec<(Instant, Instant)>,
    #[cfg(feature = "dev-log")] counters: crate::package::metadata::PngCounters,
    #[cfg(feature = "dev-log")] correction: Vec<(Instant, Instant)>,
    #[cfg(feature = "dev-log")] phases: Vec<(&'static str, usize)>,
}
fn with_owner_options(software: bool, gate_png: bool, joint: bool,
    test: impl FnOnce(CaptureOwner<'_>, Cpu, Receipt, pipeline::channel::Receiver<video::Observation>, std::sync::Arc<screen_fix_native_observation::wake::WakeEvent>, Option<PngGate>, Option<LiveFixture>, slots::CaptureMarks)) -> (OwnerResult, CaptureCounters) {
    with_owner_format(software, gate_png, joint, None, test)
}
fn with_owner_format(software: bool, gate_png: bool, joint: bool, format: Option<(SizeInt32, u32)>,
    test: impl FnOnce(CaptureOwner<'_>, Cpu, Receipt, pipeline::channel::Receiver<video::Observation>, std::sync::Arc<screen_fix_native_observation::wake::WakeEvent>, Option<PngGate>, Option<LiveFixture>, slots::CaptureMarks)) -> (OwnerResult, CaptureCounters) {
    let (size, fps) = format.unwrap_or((SIZE, 30));
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _runtime = software.then(|| crate::platform::windows::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}")));
    let parent = if joint { std::env::var_os("SCREEN_FIX_PERF_ROOT").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir) } else { std::env::temp_dir() };
    std::fs::create_dir_all(&parent).unwrap();
    let root = parent.join(format!("screen-fix-owner-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("raw/images")).unwrap();
    let worker = WorkerSession::still_fixture(root.clone());
    let controls = worker.fixture_control_receiver();
    let dispatcher = pipeline::Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
    worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
    // A controlled slow session clock keeps policy freshness independent of
    // driver/shader setup time. Wall-clock test deadlines remain real Instants.
    let frequency = clock::frequency().unwrap_or_else(|e| panic!("{e}"));
    let ticks = frequency.0.get().checked_mul(if joint || format.is_some() { 1 } else { 1000 }).unwrap();
    let clock = ClockOrigin { origin_qpc: QpcTick(clock::qpc().unwrap_or_else(|e| panic!("{e}")).0 - i64::try_from(ticks).unwrap()),
        qpc_frequency: crate::protocol::QpcFrequency(std::num::NonZeroU64::new(ticks).unwrap()) };
    let open = Receipt { clock, qpc: clock::qpc().unwrap_or_else(|e| panic!("{e}")), boundary: AdmissionBoundary {
        epoch: AdmissionEpoch(1), qpc: clock.origin_qpc, time: SessionTimeUs(0) }, tick_anchor: None };
    worker.fixture_boundary(open, false);
    let evidence = joint.then(|| crate::package::revocation::journal::Owner::<crate::package::revocation::raw::Raw>::start(root.join("raw/evidence.jsonl"), |_| {}).unwrap());
    let policy = match &evidence {
        Some(evidence) => FramePolicy::with_evidence(dispatcher.pipeline.notifier(), crate::package::revocation::raw::Capture { observer_qpc: clock.origin_qpc, frequency: clock.qpc_frequency, recorder: evidence.recorder() }),
        None => FramePolicy::with_notifications(dispatcher.pipeline.notifier()),
    };
    policy.bind_origin(open.clock);
    let disk_gate = Arc::new(std::sync::Mutex::new(()));
    let _healthy = joint.then(|| super::super::live_repair::tests::HealthyDisk::for_worker(worker.clone(), disk_gate.clone()));
    #[allow(unused_mut)]
    let mut live = evidence.as_ref().map(|evidence| {
        let handle = super::super::live_repair::Handle::fixture_create(&root, &worker, evidence.recorder()).unwrap();
        assert!(policy.attach_live(handle.clone()));
        handle.fixture_epoch(open.boundary, crate::package::metadata::SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
        LiveFixture { #[cfg(feature = "dev-log")] finish: None, #[cfg(feature = "dev-log")] events: None, #[cfg(feature = "dev-log")] root: root.clone(), #[cfg(feature = "dev-log")] handle, #[cfg(feature = "dev-log")] disk_gate: disk_gate.clone() }
    });
    if joint { joint_refresh(&policy, &worker, open, &disk_gate); }
    else { policy.publish(Some(window()), SessionTimeUs(0), open.boundary, false); }
    // Keep the initial generation while refreshing its observed time.
    let device = super::super::event_api_tests::device();
    let encoding = gpu::Encoding { format: gpu::VideoFormat::fit([size.Width as u32, size.Height as u32], size.Width as u32, fps).unwrap_or_else(|e| panic!("{e}")), software };
    let (send, receive) = pipeline::channel::channel(Arc::new(pipeline::Wake::default()));
    let (format_send, _format_receive) = super::super::pipeline::channel::channel(Default::default());
    let (_probe_send, probes) = super::super::pipeline::channel::channel(Default::default());
    let bounds = PhysicalRect::new(0, 0, size.Width, size.Height).unwrap();
    let (mark_send, mark_receive) = pipeline::channel::channel_with_capacity(Default::default(), 256);
    let (geometry_updates, _geometry) = pipeline::channel::channel_with_capacity(Default::default(), 1);
    let mut target = VideoTarget { geometry_updates, send, device: device.clone(), adapter: windows::Win32::Foundation::LUID::default().into(),
        source_bounds: bounds, encoding, rejected: 0,
        evidence: mark_send, reconfigure: format_send, probes };
    let selected = SelectedMonitor { id: MonitorId(1), key: crate::config::DisplayKey::new("owner-fixture").unwrap() };
    let output = Output { key: selected.key.clone(), identity: 1, adapter: target.adapter, bounds,
        dpi_x: None, dpi_y: None, refresh: None, rotation: 0, primary: true, hdr: false, sdr_white: None, unavailable: BTreeMap::new() };
    let (_survey, topology, _routes) = display::topology::SurveyOwner::connect(std::iter::once(selected.id), dispatcher.pipeline.notifier(), Default::default());
    let completion = super::super::gpu_completion::Owner::new(dispatcher.pipeline.notifier());
    let _retirement = CompletionGuard { owner: completion.clone(), worker: &worker };
    let painter = pixels::Painter::new(&device).unwrap_or_else(|e| panic!("{e}"));
    let budget = std::rc::Rc::new(readback::Budget::default());
    let mut images = Resources::new(&device, &painter, size, CaptureColor::Sdr, None, &budget).unwrap_or_else(|e| panic!("{e}"));
    images.thumbnails.completion = Some(completion.clone());
    let mode = MonitorCapture { device_path: "owner-fixture".into(), geometry: MonitorGeometry { id: GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) }, bounds, dpi_x: None, dpi_y: None },
        capture_epoch: CaptureEpoch(1), refresh_numerator: None, refresh_denominator: None, rotation: 0, primary: true,
        hdr: false, sdr_white_level: None, conversion: CaptureColor::Sdr, tone_map: None, fp16_fallback_hresult: None,
        border_visible: true, cursor_in_pixels: false, video_connected: true, counters: Default::default(), unavailable: BTreeMap::new() };
    topology.capture(mode.clone());
    let (png, mut rows, mut writer) = still_png::Worker::new(1);
    writer.attach_live(&policy).unwrap_or_else(|e| panic!("{e}"));
    if joint { joint_refresh(&policy, &worker, open, &disk_gate); }
    let (requests, inputs) = stills::Stills::inputs(rows.remove(0), Default::default());
    let (selection, input) = super::super::readback_selection::inputs(Default::default());
    selection.commands.send(StillCommand::Open(mode.clone(), inputs, png.clone(), clock.origin_qpc));
    let cpu = Cpu { probes: _probe_send.clone(), history: Default::default(), input, requests };
    #[allow(unused_mut)]
    let (mut ingress, journal) = writer.fixture_journal(root.join("raw/stills.jsonl"));
    #[cfg(feature = "dev-log")]
    let input_owner = if joint && software {
        let stream = crate::protocol::StreamId::Input;
        let (events, journal) = ingress.0.add(stream,
            root.join(crate::package::ArtifactKind::Journal(stream).relative_uri()), |_| {});
        live.as_mut().unwrap().events = Some(events);
        Some(journal)
    } else { None };
    #[cfg(feature = "dev-log")]
    let (port, port_rx) = sync_channel(1);
    let png_gate = gate_png.then(|| {
        let (entered, observed) = sync_channel(1); let (release, resumed) = sync_channel(1);
        writer.fixture_gate(entered, resumed, dispatcher.pipeline.notifier());
        PngGate { observed, release }
    });
    let writer_session = worker.clone();
    let layout = crate::package::metadata::AttemptLayout::still_fixture(root.clone());
    let (done, result) = sync_channel(1);
    let writer_thread = thread::spawn(move || {
        #[cfg(feature = "dev-log")]
        if joint { super::super::video_diagnostics::fixture_begin(); }
        #[cfg(feature = "dev-log")]
        let (_counters, _, outcome) = writer.run_fixture(&layout, ingress, &writer_session, |sender| {
            if joint && software { port.send(sender).map_err(|_| unavailable("Joint video exited before PNG setup"))?; }
            Ok(())
        });
        #[cfg(not(feature = "dev-log"))]
        let (_counters, _, outcome) = writer.run(&layout, ingress, &writer_session);
        #[cfg(feature = "dev-log")]
        let (correction, published, phases) = if joint {
            let intervals = super::super::video_diagnostics::fixture_intervals(super::super::video_diagnostics::Stage::PngCorrectionActive);
            let published = super::super::video_diagnostics::fixture_intervals(super::super::video_diagnostics::Stage::PngPublish);
            (intervals, published, super::super::video_diagnostics::fixture_end("joint_png", if software { 150 } else { 600 }, 0))
        } else { (Vec::new(), Vec::new(), Vec::new()) };
        #[cfg(feature = "dev-log")]
        if joint {
            eprintln!("PERF_JOINT_PNG_EXIT {}", serde_json::json!({"png":_counters,
                "error":outcome.as_ref().err().map(|_| "worker_failure")}));
        }
        let result = OwnerResult { #[cfg(feature = "dev-log")] published, #[cfg(feature = "dev-log")] counters: _counters, #[cfg(feature = "dev-log")] correction, #[cfg(feature = "dev-log")] phases };
        let _ = done.send((outcome.map_err(|e| e.to_string()), result));
    });
    #[cfg(feature = "dev-log")]
    if joint && software {
        live.as_mut().unwrap().finish = Some(port_rx.recv().expect("PNG finish queue"));
    }
    let mut converter = gpu::Converter::new(&device, encoding).unwrap_or_else(|e| panic!("{e}"));
    converter.completion = Some(completion.clone());
    let mut readbacks = readback::Readbacks::new(budget);
    readbacks.completion = Some(completion.clone());
    readbacks.output = Some(selection);
    let mut counters = CaptureCounters::default();
    counters.native_texture_bytes_peak = images.native.allocation_bytes();
    counters.still_cpu_bytes_reserved_peak = images.native.cpu_allocation_bytes();
    let mut epochs = vec![mode.clone()];
    let mut power = worker.power().monitor(selected.id, false).unwrap();
    let initial = power.receive();
    let owner = CaptureOwner { media: policy.connect_media(Default::default()), input_prefix: worker.pipeline_notify().connect_capture_prefix(selected.id).unwrap(), retirement: None, retirement_suspends: SuspendWatch::new(initial),
        pipeline: Some(dispatcher.pipeline.register(MonitorId(1)).unwrap()), completion, format: FormatState::default(),
        native_capture: None, retiring_capture: None, readbacks,
        video: VideoFeed { power, target: &mut target, suspends: SuspendWatch::new(initial),
            converter: Some(converter), pending: Default::default(), #[cfg(feature = "dev-log")] pressure: PressureLog::default(),
            #[cfg(feature = "dev-log")] diagnostics: super::super::video_diagnostics::Timings::new("owner_test") },
        output, mode, images: ResourceSlot(Some(images)), painter, device,
        interop: core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().unwrap(),
        selected: &selected, worker: &worker, frame_policy: &policy, topology: &topology, borderless: false,
        counters: &mut counters, epochs: &mut epochs, reopen_after: None, reconfiguring: false, frozen_final: None, replacement_hook: None };
    let mut guard = super::super::event_api_tests::ProbeGuard(true);
    test(owner, cpu, open, receive, controls, png_gate, live, slots::CaptureMarks { receive: mark_receive, future: None });
    guard.0 = false;
    drop(png);
    #[cfg(feature = "dev-log")]
    if let Some(input) = input_owner {
        let summary = input.finish().unwrap();
        println!("PERF_JOINT_INPUT {}", serde_json::json!({"events":summary.data_rows,"dropped":summary.dropped}));
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.offered, summary.data_rows);
        assert!(summary.data_rows > 0);
    }
    let (outcome, result) = result.recv_timeout(Duration::from_secs(if joint { 300 } else { 5 })).expect("PNG worker exit notification");
    outcome.unwrap(); writer_thread.join().unwrap(); journal.finish().unwrap();
    if let Some(evidence) = evidence {
        evidence.seal().unwrap();
        use std::io::BufRead;
        let file = std::fs::File::open(root.join("raw/evidence.jsonl")).unwrap();
        let snapshots = std::io::BufReader::new(file).lines().map(|line| {
            let raw: crate::package::revocation::raw::Raw = serde_json::from_str(&line.unwrap()).unwrap();
            u64::from(matches!(raw.source, crate::package::revocation::raw::Source::Snapshot { .. }))
        }).sum::<u64>();
        println!("PERF_EVIDENCE {}", serde_json::json!({"case":"joint","repeat":0,"accepted_snapshot_rows":snapshots,"setup_read_attempts":2}));
    }
    (result, counters)
}
fn joint_refresh(policy: &FramePolicy, worker: &WorkerSession, open: Receipt, disk_gate: &std::sync::Mutex<()>) {
    // Same test-only gate as HealthyDisk: a try-lock publication must not be
    // lost merely because the fixture sampler renewed disk health concurrently.
    let _disk = disk_gate.lock().unwrap();
    let qpc = clock::qpc().unwrap_or_else(|e| panic!("{e}"));
    policy.publish_observed_for_source(Some(window()), crate::package::revocation::raw::Read { clock: open.clock, before: qpc, after: qpc },
        open.boundary, false, policy.event_revision(), worker.active_source(open.boundary.epoch));
}

fn image(owner: &CaptureOwner<'_>, open: Receipt, sequence: u64, age: i64) -> (Texture, FrameMetadata) {
    try_image(owner, open, sequence, age).expect("native fixture slot")
}
fn try_image(owner: &CaptureOwner<'_>, open: Receipt, sequence: u64, age: i64) -> Option<(Texture, FrameMetadata)> {
    let source = pixels::texture(&owner.device, 128, 64, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false).unwrap_or_else(|e| panic!("{e}"));
    let bytes = vec![sequence as u8; 128 * 64 * 4];
    unsafe { owner.images.native.context().UpdateSubresource(&source, 0, None, bytes.as_ptr().cast(), 128 * 4, 0); }
    image_from_source(owner, open, sequence, age, &source)
}
fn image_from_source(owner: &CaptureOwner<'_>, open: Receipt, sequence: u64, age: i64,
    source: &ID3D11Texture2D) -> Option<(Texture, FrameMetadata)> {
    let mut metadata = readback::fixture_pixels(sequence).metadata;
    metadata.extent = owner.images.extent; metadata.geometry = owner.mode.geometry;
    metadata.source_t_us = SessionTimeUs(current(open).0 - age); metadata.recv_t_us = metadata.source_t_us;
    let approval = owner.frame_policy.current(open.boundary.epoch, current(open)).expect("fixture policy");
    metadata.capture_source = if approval.elevated_visit().is_some() { crate::package::metadata::SelectedSourceKind::Elevated } else { crate::package::metadata::SelectedSourceKind::Ordinary };
    metadata.approval_generation = approval.elevated_visit().map(|_| approval.generation);
    Some((owner.images.native.copy(source, None).unwrap_or_else(|e| panic!("{e}"))?, metadata))
}
fn wait_gpu(owner: &CaptureOwner<'_>) {
    wait_completions(owner, &owner.completion);
}
fn wait_completions(owner: &CaptureOwner<'_>, events: &super::super::gpu_completion::Owner) {
    let until = Instant::now() + Duration::from_secs(5);
    while events.has_pending() {
        assert!(Instant::now() < until, "completion missed deadline");
        owner.pipeline.as_ref().unwrap().service();
        events.service().unwrap_or_else(|e| panic!("{e}"));
        if events.has_pending() { owner.pipeline.as_ref().unwrap().wait(Some(until)); }
    }
}
fn deliver(owner: &mut CaptureOwner<'_>, open: Receipt) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while owner.video.pending[0].is_some() {
        assert!(Instant::now() < deadline);
        wait_gpu(owner); refresh(owner, open);
        owner.video.deliver(&open,
            Instant::now(), owner.counters, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
    }
}

fn controlled_downloads(owner: &mut CaptureOwner<'_>) -> pipeline::channel::Receiver<readback::VideoJob> {
    let (send, jobs) = readback::download_queue(1).unwrap_or_else(|e| panic!("{e}"));
    owner.video.converter.as_mut().unwrap().downloads = Some((send, owner.worker.pipeline_notify()));
    jobs
}

fn queued_input(owner: &mut CaptureOwner<'_>, open: Receipt,
    jobs: &mut pipeline::channel::Receiver<readback::VideoJob>) -> readback::VideoJob {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline);
        wait_gpu(owner);
        owner.video.deliver(&open, Instant::now(), owner.counters, &owner.media.latest().bans)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(owner.video.pending[0].is_some());
        if let Ok(job) = jobs.try_recv() { return job; }
    }
}

fn prime_input(owner: &mut CaptureOwner<'_>, open: Receipt) {
    if !owner.video.target.encoding.software { return wait_gpu(owner); }
    // Leave the completed reply for the route under test. Only this first
    // picture uses a controlled worker, subsequent inputs use local readback.
    let mut jobs = controlled_downloads(owner);
    let job = queued_input(owner, open, &mut jobs);
    thread::spawn(move || job.copy()).join().unwrap();
    owner.video.converter.as_mut().unwrap().downloads = None;
}

#[test]
#[ignore = "Windows D3D11 and Microsoft H.264 MFT, live converter handover"]
fn r17_mf_epochs_software_capture() {
    with_owner(false, false, |mut owner, cpu, open, mut receive, _, _| {
        let _mf = super::super::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        let geometry = owner.mode.geometry.id;
        let epochs = owner.epochs.len();
        let source = owner.video.target.encoding.format.source;
        authorize(&owner, open);
        let (texture, frame) = image(&owner, open, 1, 0);
        owner.video.submit(&texture, &frame, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
        deliver(&mut owner, open);
        let software = encoder::qualify_software(source, &mut |candidate| {
            let (reply, mut result) = pipeline::channel::channel_with_capacity(Default::default(), 1);
            cpu.probes.send(encoder::Probe::Picture { encoding: candidate.encoding(), reply, recovery: true });
            owner.service_ready(open, Instant::now())?;
            while matches!(owner.format.probe, Some(ProbeState::Checking { .. })) {
                wait_gpu(&owner);
                owner.service_ready(open, Instant::now())?;
            }
            let input = result.try_recv().ok().expect("software probe reply")?;
            assert!(matches!(input, super::super::encode::Input::Nv12(_)));
            encoder::self_check(candidate, input, None)
        }, &mut |_| {}).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(software.format.fps, 15);
        assert!(software.software());
        assert!(!owner.video.target.encoding.software);
        cpu.probes.send(encoder::Probe::InstallSoftware(software.encoding()));
        owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
        assert!(owner.video.target.encoding.software && owner.format.probe.is_none());
        assert_eq!(owner.mode.geometry.id, geometry);
        assert_eq!(owner.epochs.len(), epochs);
        refresh(&owner, open);
        let (texture, frame) = image(&owner, open, 2, 0);
        owner.video.submit(&texture, &frame, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
        deliver(&mut owner, open);
        let old = receive.try_recv().ok().expect("retained HW input");
        let new = receive.try_recv().ok().expect("first SW input");
        assert!(matches!(old.input, super::super::encode::Input::Texture(_)));
        assert!(matches!(new.input, super::super::encode::Input::Nv12(_)));
        assert_eq!(new.metadata.id, frame.id);
        assert_eq!(new.metadata.source_t_us, frame.source_t_us);
        assert_eq!(new.metadata.geometry.id, geometry);
        drop(new);
        software.finish().unwrap_or_else(|e| panic!("{e}"));
        eprintln!("MF_SOFTWARE_CAPTURE fps=15 hw_tail=1 nv12=1 geometry_unchanged=true");
    });
}

#[test]
#[ignore = "manual E5 software download loss, admission change and recovery"]
fn e5_capture_nv12_queued_delivery() {
    with_owner_options(true, false, false, |mut owner, _, open, mut receive, _, _, _, mut marks| {
        authorize(&owner, open);
        let mut jobs = controlled_downloads(&mut owner);
        for sequence in 1..=3 {
            let (texture, metadata) = image(&owner, open, sequence, (3 - sequence as i64) * 50_000);
            owner.video.submit(&texture, &metadata, SIZE, Instant::now(), owner.counters)
                .unwrap_or_else(|e| panic!("{e}"));
            drop(texture);
            let job = queued_input(&mut owner, open, &mut jobs);
            if sequence == 1 {
                // Simulate eviction: the reply sender disappears while the queue stays open.
                drop(job);
                deliver(&mut owner, open);
                assert_eq!(marks.receive.depth(), 1);
                let timeline = slots::Timeline::new(open.boundary.time, 30).unwrap_or_else(|e| panic!("{e}"));
                let evidence = slots::Evidence::new(64);
                marks.apply(open.boundary.epoch, timeline, &evidence).unwrap_or_else(|e| panic!("{e}"));
                let slot = timeline.containing(metadata.source_t_us).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(evidence.pressure(slot), Some(slots::Missing::ConversionPressure));
            } else if sequence == 2 {
                let mut changed = open;
                changed.boundary.epoch = AdmissionEpoch(2);
                owner.video.deliver(&changed, Instant::now(), owner.counters, &owner.media.latest().bans)
                    .unwrap_or_else(|e| panic!("{e}"));
                assert!(owner.video.pending[0].is_none());
                assert!(!owner.video.discarded_copy_released().unwrap_or_else(|e| panic!("{e}")));
                thread::spawn(move || job.copy()).join().unwrap();
                owner.video.deliver(&changed, Instant::now(), owner.counters, &owner.media.latest().bans)
                    .unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(owner.counters.video_discarded, 1);
            } else {
                thread::spawn(move || job.copy()).join().unwrap();
                deliver(&mut owner, open);
                let sent = receive.try_recv().unwrap();
                assert_eq!(sent.metadata.id, metadata.id);
                let super::super::encode::Input::Nv12(frame) = sent.input else { panic!("expected native NV12") };
                assert_eq!(frame.length, 128 * 64 * 3 / 2);
            }
            assert!(!owner.video.converter.as_ref().unwrap().fixture_copy_pending());
            assert_eq!(owner.counters.video_pressure, 1);
            assert_eq!(marks.receive.depth(), 0);
            assert!(receive.try_recv().is_err());
            #[cfg(feature = "dev-log")]
            assert_eq!(owner.video.diagnostics.fixture_count(super::super::video_diagnostics::Stage::ReadyToDeliver),
                u64::from(sequence == 3));
        }
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
}

struct UnblockPause { worker: WorkerSession, receipt: Receipt, armed: bool }
impl Drop for UnblockPause {
    fn drop(&mut self) { if self.armed { self.worker.fixture_stop(self.receipt); } }
}

#[test]
#[ignore = "manual E5 ordinary/elevated/early video routes in hardware and software input modes"]
fn e5_capture_three_video_routes() {
    for software in [false, true] {
        with_owner(software, false, |mut owner, _, open, mut receive, _, _| {
            authorize(&owner, open);
            let limit = if software { 1 } else { 2 };
            let mut ids = Vec::new();
            for index in 0..=limit {
                let (texture, frame) = image(&owner, open, index as u64 + 1, 100_000 - index as i64 * 40_000);
                owner.video.submit(&texture, &frame, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                if index < limit { ids.push((frame.id, frame.source_t_us)); }
            }
            assert_eq!(owner.video.pending.iter().flatten().count(), limit);
            assert_eq!(owner.counters.video_pressure, 1);
            deliver(&mut owner, open);
            let outputs: Vec<_> = std::iter::from_fn(|| receive.try_recv().ok()).collect();
            assert_eq!(outputs.iter().map(|o| (o.metadata.id, o.metadata.source_t_us)).collect::<Vec<_>>(), ids);
            if !software {
                use super::super::encode::Input;
                let (Input::Texture(a), Input::Texture(b)) = (&outputs[0].input, &outputs[1].input)
                    else { panic!("expected hardware outputs") };
                assert!(!std::sync::Arc::ptr_eq(a, b));
            }
            drop(outputs);
            if !software {
                for n in 4..=5 {
                    let (texture, frame) = image(&owner, open, n, 0);
                    owner.video.submit(&texture, &frame, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                }
                owner.video.discard(owner.counters);
                assert_eq!(owner.counters.video_discarded, 2);
                assert!(owner.video.pending.iter().all(Option::is_none));
                wait_gpu(&owner);
                assert!(receive.try_recv().is_err());

                // Both outputs have completed. A late ban covers only the older
                // source. The same delivery pass must still forward the second.
                let (first, a) = image(&owner, open, 6, 80_000);
                let (second, b) = image(&owner, open, 7, 40_000);
                owner.video.submit(&first, &a, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                owner.video.submit(&second, &b, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                wait_gpu(&owner);
                let policy = FramePolicy::default();
                policy.foreground_unavailable_at(Some(a.source_t_us));
                policy.publish(Some(window()), b.source_t_us, open.boundary, false);
                let bans = policy.fixture_bans();
                assert!(bans.rejects(&a) && !bans.rejects(&b));
                owner.video.deliver(&open, Instant::now(), owner.counters, &bans).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(owner.counters.video_discarded, 3);
                let sent = receive.try_recv().unwrap();
                assert_eq!((sent.metadata.id, sent.metadata.source_t_us), (b.id, b.source_t_us));
                assert!(receive.try_recv().is_err());
                assert!(owner.video.pending.iter().all(Option::is_none));
            }
            owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
        });
        for route in 0..3 {
            with_owner(software, false, |mut owner, _, open, mut receive, _, _| {
                // Establish a fresh, older approval interval before generated content.
                authorize(&owner, open);
                if route == 1 { elevated(&owner, open, 0); }
                let (first, a) = image(&owner, open, 1, 100_000);
                owner.video.submit(&first, &a, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                assert!(owner.video.pending[0].is_some());
                #[cfg(feature = "dev-log")]
                {
                    use super::super::gpu_completion::Kind;
                    let converter = owner.video.converter.as_ref().unwrap();
                    let sample = &owner.video.pending[0].as_ref().unwrap().sample;
                    assert!(owner.completion.available(Kind::Conversion));
                    let _ = converter.fence_ready(sample).unwrap_or_else(|e| panic!("{e}"));
                    assert!(owner.completion.available(Kind::Conversion));
                }
                prime_input(&mut owner, open);
                assert!(receive.try_recv().is_err());
                assert!(owner.video.pending[0].is_some());
                // The old result is readable but not delivered. The route must
                // send it before admitting the second conversion.
                let (second, b) = image(&owner, open, 2, 10_000);
                refresh(&owner, open);
                match route {
                    0 => owner.images.publish(second, b.clone(), &owner.painter, &mut owner.video,
                        SIZE, Instant::now(), owner.counters, &open, &owner.media.latest().bans),
                    1 => owner.images.publish(second, b.clone(), &owner.painter, &mut owner.video,
                        SIZE, Instant::now(), owner.counters, &open, &owner.media.latest().bans),
                    _ => {
                        owner.video.deliver(&open, Instant::now(), owner.counters, &owner.media.latest().bans)
                            .unwrap_or_else(|e| panic!("{e}"));
                        owner.video.submit(&second, &b, SIZE, Instant::now(), owner.counters).map(|_| None)
                    }
                }.unwrap_or_else(|e| panic!("{e}"));
                deliver(&mut owner, open); wait_gpu(&owner);
                let outputs: Vec<_> = std::iter::from_fn(|| receive.try_recv().ok()).collect();
                assert_eq!(outputs.len(), 2, "route={route} software={software}");
                assert_eq!(outputs[0].metadata.id, a.id); assert_eq!(outputs[1].metadata.id, b.id);
                for output in &outputs {
                    match &output.input {
                        super::super::encode::Input::Nv12(frame) => { assert!(software); assert_eq!(frame.length, 128 * 64 * 3 / 2); }
                        super::super::encode::Input::Memory(_) => panic!("unexpected software copy"),
                        super::super::encode::Input::Texture(_) => assert!(!software),
                    }
                }
                owner.video.deliver(&open, Instant::now(), owner.counters, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
                assert!(receive.try_recv().is_err(), "duplicate delivery");
                owner.images.thumbnails.cancel();
                owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
            });
        }
    }
}

#[test]
#[ignore = "manual E5 capture service: provisional ordinary payload and stale epoch/elevated rejection"]
fn e5_capture_service_and_stale_video() {
    for elevated_source in [false, true] {
      for change in 0..3 {
        with_owner(true, false, |mut owner, mut cpu, open, mut receive, _, _| {
            authorize(&owner, open);
            if elevated_source { elevated(&owner, open, 0); }
            let (texture, metadata) = image(&owner, open, 1, 0);
            let frame = owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
                SIZE, Instant::now(), owner.counters, &open, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
            owner.still_event(frame.expect("admitted fixture frame"));
            assert!(cpu.select(&mut owner, &metadata));
            assert!(owner.video.pending[0].is_some());
            // Close current intake before servicing this already admitted payload.
            let mut active = open;
            if change == 1 {
                active.boundary.epoch = AdmissionEpoch(2);
                owner.worker.fixture_boundary(active, false);
                owner.frame_policy.publish(Some(window()), current(active), active.boundary, true);
            } else if change == 0 { owner.frame_policy.clear(); }
            else {
                prime_input(&mut owner, open);
                assert!(receive.try_recv().is_err());
                assert!(owner.video.pending[0].is_some());
                owner.video.target.probes = pipeline::channel::channel(Default::default()).1;
            }
            let original = owner.video.pending[0].as_ref().unwrap().deadline;
            let deadline = Instant::now() + Duration::from_secs(5);
            while owner.video.pending[0].is_some() || owner.readbacks.has_pending() || !cpu.drained() || owner.images.thumbnails.has_pending() {
                assert!(Instant::now() < deadline, "capture service did not drain");
                owner.pipeline.as_ref().unwrap().service();
                owner.completion.service().unwrap_or_else(|e| panic!("{e}"));
                owner.service_ready(active, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
                cpu.service(&mut owner, active);
                if let Some(pending) = &owner.video.pending[0] { assert_eq!(pending.deadline, original); }
                if owner.video.pending[0].is_some() || owner.readbacks.has_pending() || !cpu.drained() || owner.images.thumbnails.has_pending() {
                    owner.pipeline.as_ref().unwrap().wait(Some(deadline));
                }
            }
            if change == 0 && !owner.media.latest().bans.rejects(&metadata) {
                let output = receive.try_recv().expect("admitted payload must survive until temporal repair");
                assert_eq!(output.metadata.id, metadata.id);
                assert_eq!(output.metadata.admission, metadata.admission);
                assert_eq!(output.metadata.approval_generation, metadata.approval_generation);
                assert_eq!(output.metadata.source_t_us, metadata.source_t_us);
                assert_eq!(output.metadata.source_uncertainty_us, metadata.source_uncertainty_us);
                assert_eq!(output.metadata.capture_source, metadata.capture_source);
                drop(output);
                assert!(receive.try_recv().is_err(), "duplicate provisional delivery");
            } else {
                assert!(receive.try_recv().is_err(), "obsolete epoch, withdrawn frame or unavailable video delivered");
            }
            if change == 2 { assert!(owner.video.converter.is_none(), "unavailable video retained its converter"); }
            wait_gpu(&owner);
            owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
        });
      }
    }
}

#[test]
#[ignore = "manual E5 actual capture pause/resume and stop while still work is pending"]
fn e5_capture_pause_resume_and_stop_drain() {
    for stopping in [false, true] {
      for stage in 0..3 {
        with_owner(true, stage == 2, |mut owner, mut cpu, open, mut receive, controls, gate| {
            authorize(&owner, open);
            let (texture, metadata) = image(&owner, open, 1, 0);
            let frame = owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
                SIZE, Instant::now(), owner.counters, &open, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
            owner.still_event(frame.expect("admitted fixture frame"));
            assert!(cpu.select(&mut owner, &metadata));
            if stage > 0 {
                cpu.service(&mut owner, open);
            }
            let mut held = None;
            if let Some(gate) = gate {
                let until = Instant::now() + Duration::from_secs(5);
                loop {
                    assert!(Instant::now() < until, "PNG job did not enter its controlled gate");
                    if gate.observed.try_recv().is_ok() { break; }
                    refresh(&owner, open);
                    owner.pipeline.as_ref().unwrap().service();
                    owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
                    cpu.service(&mut owner, open);
                    if gate.observed.try_recv().is_ok() { break; }
                    owner.pipeline.as_ref().unwrap().wait(Some(until));
                }
                assert!(owner.images.native.cpu.used() > 0);
                assert!(!cpu.drained());
                held = Some(gate);
            }
            // Outcomes delivered before the boundary are not pause publications.
            let _: Vec<_> = std::iter::from_fn(|| receive.try_recv().ok()).collect();
            let closed = boundary_now(open, open.boundary.epoch);
            let cutoff = closed.boundary;
            owner.worker.fixture_boundary(closed, true);
            if stopping {
                let root = owner.worker.config().output_root().to_owned();
                let stopped = boundary_now(open, open.boundary.epoch);
                owner.worker.fixture_stop(stopped);
                let drain = owner.begin_stop(cutoff);
                while let CapturePoll::Wait(next) = owner.poll_stop(&drain).unwrap_or_else(|e| panic!("{e}")) {
                    wait_pipeline(owner.pipeline.as_ref(), next);
                }
                if stage == 2 { assert!(!cpu.drained()); }
                drop(held);
                cpu.finish_selected(&mut owner, cutoff);
                owner.close_capture(Ok(Some(cutoff))).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(std::fs::read_dir(root.join("raw/images")).unwrap().count(), 1,
                    "Stop must finish the selected image from each pending stage");
                return;
            }
            let control = owner.worker.clone();
            let reopened = boundary_now(open, AdmissionEpoch(2));
            // Use the real finish_pause wake, not a sleep-based test release.
            let resume = thread::spawn(move || {
                let mut guard = UnblockPause { worker: control.clone(), receipt: closed, armed: true };
                let until = Instant::now() + Duration::from_secs(8);
                while !control.fixture_capture_paused(MonitorId(1)) {
                    let remaining = until.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "capture pause acknowledgement");
                    controls.wait_messages(remaining.as_millis() as u32).unwrap();
                }
                control.fixture_boundary(reopened, false);
                guard.armed = false;
            });
            let mut pause = owner.begin_pause(cutoff);
            cpu.receive(&mut owner);
            cpu.requests.input_progress(SessionTimeUs(cutoff.time.0 + 1), true);
            cpu.history.step(owner.worker, owner.frame_policy, owner.media.latest(), false,
                Instant::now(), None, owner.input_prefix.latest_limits()).unwrap_or_else(|e| panic!("{e}"));
            loop {
                if let Some(pipeline) = &owner.pipeline { pipeline.service(); }
                match owner.poll_pause(cutoff, &mut pause, open.clock).unwrap_or_else(|e| panic!("{e}")) {
                    PausePoll::Resumed(start) => {
                        assert_eq!(start.boundary, reopened.boundary);
                        assert_eq!(start.clock, open.clock);
                        break;
                    }
                    PausePoll::Stopped => panic!("stopped before resume"),
                    PausePoll::Wait(deadline) => wait_pipeline(owner.pipeline.as_ref(), deadline),
                }
            }
            resume.join().unwrap();
            // The native side may retire independently while PNG owns a buffer.
            if stage == 2 { assert!(!cpu.drained()); }
            drop(held);
            cpu.finish_selected(&mut owner, cutoff);
            assert!(!owner.completion.has_pending());
            assert!(owner.video.pending[0].is_none());
            assert!(!owner.readbacks.has_pending());
            assert!(cpu.drained());
            assert!(receive.try_recv().is_err(), "paused video was published");
            assert_eq!(owner.images.native.cpu.used(), 0);
            // Stop follows the real finish path after a successful reopening.
            owner.worker.fixture_boundary(Receipt { boundary: reopened.boundary, ..reopened }, true);
            owner.finish(Ok(Some(reopened.boundary))).unwrap_or_else(|e| panic!("{e}"));
        });
      }
    }
}

#[test]
#[ignore = "manual E5 production format barrier, retirement suspend adjustment and terminal reporting"]
fn e5_capture_retirement_format_and_fault() {
    with_owner(false, false, |mut owner, mut cpu, open, _, _, _| {
        let pending = owner.completion.prepare(&owner.device, super::super::gpu_completion::Kind::Still)
            .unwrap_or_else(|e| panic!("{e}")).unwrap().submit(owner.images.native.context()).unwrap_or_else(|e| panic!("{e}"));
        drop(pending);
        owner.retirement = Some(Instant::now() - Duration::from_secs(1));
        owner.worker.fixture_suspend_resume();
        owner.update_retirement().unwrap_or_else(|e| panic!("{e}"));
        let adjusted = owner.retirement.unwrap();
        assert!(adjusted > Instant::now());
        owner.update_retirement().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(owner.retirement, Some(adjusted));
        let (reply, result) = sync_channel(1);
        assert!(reply.send(FormatReply::ChangedAgain).is_ok());
        owner.format.pending = Some(PendingFormat { reply: result, probe_device: None });
        let mut intake = Intake::new(owner.worker);
        assert!(owner.on_format_reply(None, None, &mut intake).unwrap_or_else(|e| panic!("{e}")).is_none());
        assert!(owner.format.pending.is_some(), "format reply consumed before old registrations retired");
        wait_gpu(&owner);
        owner.update_retirement().unwrap_or_else(|e| panic!("{e}"));
        assert!(owner.retirement.is_none());
        cpu.receive(&mut owner);
        assert!(cpu.drained());
        owner.on_format_reply(None, None, &mut intake).unwrap_or_else(|e| panic!("{e}"));
        assert!(owner.format.pending.is_none());
        assert!(cpu.drained());
        let released = owner.images.native.fixture_released();
        assert!(!released());
        owner.replacement_hook = Some(Box::new(move || assert!(released(), "old GPU/RAM pool survived until new allocation")));
        owner.replace_resources(SizeInt32 { Width: 256, Height: 128 }, CaptureColor::Sdr, None, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(owner.images.extent, FrameExtent::new(256, 128).unwrap());
        assert_eq!(owner.images.native.cpu.used(), 0);
        assert_eq!(owner.images.native.allocation_bytes(), 4 * 256 * 128 * 4);
        let worker = owner.worker.clone();
        let error = owner.completion.prepare(&owner.device, super::super::gpu_completion::Kind::Still)
            .unwrap_or_else(|e| panic!("{e}")).unwrap()
            .inject_failure(super::super::gpu_completion::InjectFailure::Registration)
            .submit(owner.images.native.context()).err().expect("injected failure");
        assert!(owner.finish(Err(error)).is_err());
        assert!(worker.attempt_failed());
        assert!(worker.stop_requested(), "capture terminal error must request Stop");
        let _ = open;
    });
}

#[test]
#[ignore = "manual E5 readback, thumbnail and PNG progress during policy contention"]
fn e5_capture_pending_approval_services_other_work() {
    with_owner(true, true, |mut owner, mut cpu, open, mut receive, _, gate| {
        elevated(&owner, open, 0);
        let (texture, metadata) = image(&owner, open, 1, 10_000);
        let frame = owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
            SIZE, Instant::now(), owner.counters, &open, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
        owner.still_event(frame.expect("admitted fixture frame"));
        assert!(cpu.select(&mut owner, &metadata));
        let original = owner.video.pending[0].as_ref().unwrap().deadline;
        let policy = owner.frame_policy;
        let gate = gate.unwrap();
        policy.fixture_with_write(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut encoding = false;
            loop {
                assert!(Instant::now() < deadline);
                owner.pipeline.as_ref().unwrap().service();
                owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
                cpu.service(&mut owner, open);
                if let Some(pending) = &owner.video.pending[0] { assert_eq!(pending.deadline, original); }
                encoding |= gate.observed.try_recv().is_ok();
                if encoding && owner.video.pending[0].is_none() && !owner.readbacks.has_pending() && !owner.images.thumbnails.has_pending() { break; }
                owner.pipeline.as_ref().unwrap().wait(Some(deadline));
            }
            assert!(owner.images.native.cpu.used() > 0);
        });
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(5);
        while owner.video.pending[0].is_some() || !cpu.drained() {
            assert!(Instant::now() < deadline);
            refresh(&owner, open);
            owner.pipeline.as_ref().unwrap().service();
            owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            cpu.service(&mut owner, open);
            if owner.video.pending[0].is_some() || !cpu.drained() { owner.pipeline.as_ref().unwrap().wait(Some(deadline)); }
        }
        assert_eq!(std::iter::from_fn(|| receive.try_recv().ok()).count(), 1);
        wait_gpu(&owner);
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
}

#[test]
#[ignore = "manual E5 elevated permission revoked while a real PNG job owns the pixels"]
fn e5_capture_revoked_png_cannot_publish() {
    let mut output = None;
    with_owner(true, true, |mut owner, mut cpu, open, mut receive, _, gate| {
        output = Some(owner.worker.config().output_root().to_owned());
        eprintln!("PERF_LAST phase=revoke_open");
        let opening = elevated(&owner, open, 0);
        let visit = owner.media.latest().elevated().unwrap().elevated_visit().unwrap();
        let (texture, metadata) = image(&owner, open, 1, 10_000);
        let frame = owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
            SIZE, Instant::now(), owner.counters, &open, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
        owner.still_event(frame.expect("admitted fixture frame"));
        assert!(cpu.select(&mut owner, &metadata));
        let gate = gate.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline);
            owner.pipeline.as_ref().unwrap().service();
            // Deliberately keep video uncollected; only still/thumbnail consumers
            // progress before revocation, then normal capture service sees it.
            owner.readbacks.poll(&owner.images.native, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            cpu.service(&mut owner, open);
            if gate.observed.try_recv().is_ok() { break; }
            owner.pipeline.as_ref().unwrap().wait(Some(deadline));
        }
        assert!(owner.images.native.cpu.used() > 0);
        assert!(open.clock.time(opening).unwrap() <= metadata.source_t_us);
        assert!(!owner.media.latest().bans.rejects(&metadata));
        eprintln!("PERF_LAST phase=revoke_issue");
        owner.frame_policy.restrict_elevated(visit, opening);
        eprintln!("PERF_LAST phase=revoke_check");
        assert!(owner.media.latest().bans.rejects(&metadata));
        drop(gate);
        while !cpu.drained() || owner.video.pending[0].is_some() {
            assert!(Instant::now() < deadline);
            owner.pipeline.as_ref().unwrap().service();
            owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            cpu.service(&mut owner, open);
            if !cpu.drained() || owner.video.pending[0].is_some() { owner.pipeline.as_ref().unwrap().wait(Some(deadline)); }
        }
        assert!(receive.try_recv().is_err());
        assert_eq!(std::fs::read_dir(owner.worker.config().output_root().join("raw/images")).unwrap().count(), 0);
        wait_gpu(&owner);
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
    // The writer can still be active when the capture owner returns.
    let raw = output.unwrap().join("raw");
    assert_eq!(std::fs::read_dir(raw.join("images")).unwrap().count(), 0);
    for line in std::fs::read_to_string(raw.join("stills.jsonl")).unwrap().lines() {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_ne!(row["kind"], "still");
        assert!(row["file"].is_null() && row["seen_file"].is_null());
    }
}

#[cfg(feature = "dev-log")]
#[test]
#[ignore = "manual E5 selection diagnostics: interval mismatch versus released payload; real native frame"]
fn e5_history_selection_diagnostics() {
    with_owner(true, false, |mut owner, mut cpu, open, _, _, _| {
        authorize(&owner, open);
        let (texture, metadata) = image(&owner, open, 1, 100_000);
        let id = metadata.id;
        let interval = super::super::still_time::Interval { geometry: metadata.geometry.id,
            capture: metadata.id.epoch, admission: metadata.admission, elevated: false };
        let adjustment = super::super::still_time::Adjustment::from_receipt(current(open), None).unwrap();
        let mut mismatch = interval;
        mismatch.admission = AdmissionEpoch(interval.admission.0 + 1);
        drop(texture);
        let stamp = (&metadata).into();
        owner.still_event(StillMessage::Frame { metadata: metadata.into(), score: None });
        owner.still_event(StillMessage::Still(stamp, Err(readback::Rejected::Pressure), Instant::now()));
        cpu.receive(&mut owner);
        let (_, history, _) = cpu.history.fixture(MonitorId(1));
        let output = crate::devlog::capture_fixture(|| {
            let pair = super::super::still_time::preceding(history, mismatch, adjustment, (60, 1));
            assert!(matches!(pair.before, Err(super::super::still_time::Missing::NoEligibleFrame)));
            let pair = super::super::still_time::preceding(history, interval, adjustment, (60, 1));
            assert_eq!(pair.before.unwrap().metadata.id, id);
        });
        assert!(output.contains("reject_admission=1"));
        assert!(output.contains("candidate=true"));
        assert!(!output.contains("source_t_us="));
        assert!(!output.contains("frame_id="));
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
}


#[cfg(feature = "dev-log")]
#[path = "integration_tests/joint.rs"]
pub(super) mod joint;

#[cfg(feature = "dev-log")]
#[path = "integration_tests/gpu_matrix.rs"]
mod gpu_matrix;
