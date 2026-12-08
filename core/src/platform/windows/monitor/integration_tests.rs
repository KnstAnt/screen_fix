//! Controlled admission fixtures call the production capture methods. D3D, PNG,
//! journal and completion routing remain real; OS input classification is separate.
use super::*;
use crate::protocol::{ClockOrigin, PhysicalRect, WindowId, ipc::ProcessInstance};
use super::super::{context::identity::WindowProcess, pipeline};
use std::{collections::BTreeMap, num::NonZeroU32};

const SIZE: SizeInt32 = SizeInt32 { Width: 128, Height: 64 };
fn current(open: Receipt) -> SessionTimeUs { open.clock.time(clock::qpc().unwrap_or_else(|e| panic!("{e}"))).unwrap_or_else(|e| panic!("{e}")) }
fn window() -> WindowProcess {
    WindowProcess { window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 }, thread: NonZeroU32::MIN }
}
fn refresh(owner: &CaptureOwner<'_>, open: Receipt) {
    let now = current(open);
    if let Some(visit) = owner.frame_policy.current(open.boundary.epoch, now).and_then(|a| a.elevated_visit()) {
        owner.frame_policy.publish_elevated(visit, SessionTimeUs(now.0 - 200_000), now, now, open.boundary, open.clock);
    } else { owner.frame_policy.publish(Some(window()), now, open.boundary, false); }
}
fn elevated(owner: &CaptureOwner<'_>, open: Receipt, certificate_age: i64) {
    use crate::protocol::{FocusGeneration, ipc::elevated::VisitBinding};
    let now = current(open);
    let visit = VisitBinding { epoch: open.boundary.epoch, source_generation: std::num::NonZeroU64::MIN,
        grant: std::num::NonZeroU64::MIN, witness_revision: 0, foreground: window().into(), focus_generation: FocusGeneration(1),
        focus_revision: 0, resync_revision: std::num::NonZeroU64::MIN };
    owner.frame_policy.publish_elevated(visit, SessionTimeUs(now.0 - 200_000), now,
        SessionTimeUs(now.0 - certificate_age), open.boundary, open.clock);
}

fn authorize(owner: &CaptureOwner<'_>, open: Receipt) {
    let now = current(open).0;
    for offset in [200_000, 160_000, 120_000, 80_000, 40_000, 0] {
        owner.frame_policy.publish(Some(window()), SessionTimeUs(now - offset), open.boundary, offset == 200_000);
    }
}

struct PngGate { observed: Receiver<()>, release: SyncSender<()> }
impl Drop for PngGate { fn drop(&mut self) { let _ = self.release.try_send(()); } }

fn with_owner(software: bool, gate_png: bool, test: impl FnOnce(CaptureOwner<'_>, Receipt, pipeline::channel::Receiver<video::Observation>, Receiver<()>, Option<PngGate>)) {
    let _ = with_owner_options(software, gate_png, false, |owner, open, receive, controls, gate, _| test(owner, open, receive, controls, gate));
}
struct LiveFixture {
    #[cfg(feature = "dev-log")] root: std::path::PathBuf,
    #[cfg(feature = "dev-log")] handle: super::super::live_repair::Handle,
    #[cfg(feature = "dev-log")] disk_gate: Arc<std::sync::Mutex<()>>,
}
struct OwnerResult {
    #[cfg(feature = "dev-log")] counters: crate::package::metadata::PngCounters,
    #[cfg(feature = "dev-log")] correction: Vec<(Instant, Instant)>,
    #[cfg(feature = "dev-log")] phases: Vec<(&'static str, usize)>,
}
fn with_owner_options(software: bool, gate_png: bool, joint: bool,
    test: impl FnOnce(CaptureOwner<'_>, Receipt, pipeline::channel::Receiver<video::Observation>, Receiver<()>, Option<PngGate>, Option<LiveFixture>)) -> (OwnerResult, CaptureCounters) {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let parent = if joint { std::env::var_os("SCREEN_FIX_PERF_ROOT").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir) } else { std::env::temp_dir() };
    std::fs::create_dir_all(&parent).unwrap();
    let root = parent.join(format!("screen-fix-owner-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("raw/images")).unwrap();
    let mut worker = WorkerSession::still_fixture(root.clone());
    let controls = worker.fixture_control_receiver();
    let dispatcher = pipeline::Dispatcher::start([MonitorId(1)].into_iter()).unwrap();
    worker.connect_fixture_pipeline(dispatcher.pipeline.clone());
    // A controlled slow session clock keeps policy freshness independent of
    // driver/shader setup time. Wall-clock test deadlines remain real Instants.
    let frequency = clock::frequency().unwrap_or_else(|e| panic!("{e}"));
    let ticks = frequency.0.get().checked_mul(if joint { 1 } else { 1000 }).unwrap();
    let clock = ClockOrigin { origin_qpc: QpcTick(clock::qpc().unwrap_or_else(|e| panic!("{e}")).0 - i64::try_from(ticks).unwrap()),
        qpc_frequency: crate::protocol::QpcFrequency(std::num::NonZeroU64::new(ticks).unwrap()) };
    let open = Receipt { clock, qpc: clock::qpc().unwrap_or_else(|e| panic!("{e}")), boundary: AdmissionBoundary {
        epoch: AdmissionEpoch(1), qpc: clock.origin_qpc, time: SessionTimeUs(0) }, tick_anchor: None };
    worker.fixture_boundary(open, false);
    let evidence = joint.then(|| crate::package::revocation::journal::Owner::<crate::package::revocation::raw::Raw>::start(root.join("raw/evidence.jsonl"), |_| {}).unwrap());
    let policy = match &evidence {
        Some(evidence) => FramePolicy::with_evidence(dispatcher.pipeline.notifier(), crate::package::revocation::raw::Capture { clock, recorder: evidence.recorder() }),
        None => FramePolicy::with_notifications(dispatcher.pipeline.notifier()),
    };
    let disk_gate = Arc::new(std::sync::Mutex::new(()));
    let _healthy = joint.then(|| super::super::live_repair::tests::HealthyDisk::for_worker(worker.clone(), disk_gate.clone()));
    let live = evidence.as_ref().map(|evidence| {
        let handle = super::super::live_repair::Handle::fixture_create(&root, &worker, evidence.recorder()).unwrap();
        assert!(policy.attach_live(handle.clone()));
        handle.fixture_epoch(open.boundary, crate::package::metadata::SelectedSourceKind::Ordinary, None).unwrap_or_else(|e| panic!("{e}"));
        LiveFixture { #[cfg(feature = "dev-log")] root: root.clone(), #[cfg(feature = "dev-log")] handle, #[cfg(feature = "dev-log")] disk_gate: disk_gate.clone() }
    });
    if joint { joint_refresh(&policy, &worker, open, &disk_gate); }
    else { policy.publish(Some(window()), SessionTimeUs(0), open.boundary, false); }
    // Keep the initial generation while refreshing its observed time.
    let device = super::super::event_api_tests::device();
    let encoding = gpu::Encoding { format: gpu::VideoFormat::fit([128, 64], 128, 30).unwrap_or_else(|e| panic!("{e}")), software };
    let (send, receive) = pipeline::channel::channel(Arc::new(pipeline::Wake::default()));
    let (format_send, _format_receive) = super::super::pipeline::channel::channel(Default::default());
    let (_probe_send, probes) = super::super::pipeline::channel::channel(Default::default());
    let bounds = PhysicalRect::new(0, 0, 128, 64).unwrap();
    let timeline = slots::Timeline::new(SessionTimeUs(0), 30).unwrap_or_else(|e| panic!("{e}"));
    let mut target = VideoTarget { send, device: device.clone(), adapter: windows::Win32::Foundation::LUID::default().into(),
        source_bounds: bounds, encoding, rejected: 0, unavailable: Arc::new(AtomicBool::new(false)),
        evidence: Arc::new(slots::Evidence::new(256)), reconfigure: format_send, probes,
        pacing: Arc::new(RwLock::new(Some((AdmissionEpoch(1), timeline)))) };
    let selected = SelectedMonitor { id: MonitorId(1), key: crate::config::DisplayKey::new("owner-fixture").unwrap() };
    let output = Output { key: selected.key.clone(), identity: 1, adapter: target.adapter, bounds,
        dpi_x: None, dpi_y: None, refresh: None, rotation: 0, primary: true, hdr: false, sdr_white: None, unavailable: BTreeMap::new() };
    let topology = display::topology::Topology::with_notifications(dispatcher.pipeline.notifier());
    let completion = super::super::gpu_completion::Owner::new(dispatcher.pipeline.notifier());
    let _retirement = CompletionGuard { owner: completion.clone(), worker: &worker };
    let painter = pixels::Painter::new(&device).unwrap_or_else(|e| panic!("{e}"));
    let budget = Arc::new(readback::Budget::default());
    let mut images = Resources::new(&device, &painter, SIZE, CaptureColor::Sdr, None, &budget).unwrap_or_else(|e| panic!("{e}"));
    images.thumbnails.completion = Some(completion.clone());
    images.native.cpu.connect_notifications(dispatcher.pipeline.notifier());
    let mode = MonitorCapture { device_path: "owner-fixture".into(), geometry: MonitorGeometry { id: GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) }, bounds, dpi_x: None, dpi_y: None },
        capture_epoch: CaptureEpoch(1), refresh_numerator: None, refresh_denominator: None, rotation: 0, primary: true,
        hdr: false, sdr_white_level: None, conversion: CaptureColor::Sdr, tone_map: None, fp16_fallback_hresult: None,
        border_visible: true, cursor_in_pixels: false, video_connected: true, counters: Default::default(), unavailable: BTreeMap::new() };
    topology.capture(mode.clone());
    let (png, mut rows, mut writer) = still_png::Worker::new(1);
    if joint { writer.attach_live(policy.clone()).unwrap_or_else(|e| panic!("{e}")); joint_refresh(&policy, &worker, open, &disk_gate); }
    let (requests, observations) = stills::Stills::new(rows.remove(0), budget.clone());
    requests.connect_notifications(dispatcher.pipeline.notifier());
    let (ingress, journal) = crate::package::journal::JournalOwner::spawn(crate::protocol::StreamId::Stills,
        root.join("raw/stills.jsonl"), crate::package::journal::JournalLimits::for_stream(crate::protocol::StreamId::Stills), |_| {}).unwrap();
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
        let (_counters, _, outcome) = writer.run(&layout, ingress, &writer_session);
        #[cfg(feature = "dev-log")]
        let (correction, phases) = if joint {
            let intervals = super::super::video_diagnostics::fixture_intervals(super::super::video_diagnostics::Stage::PngCorrectionActive);
            (intervals, super::super::video_diagnostics::fixture_end("joint_png", 600, 0))
        } else { (Vec::new(), Vec::new()) };
        #[cfg(feature = "dev-log")]
        if joint {
            eprintln!("PERF_JOINT_PNG_EXIT {}", serde_json::json!({"png":_counters,
                "error":outcome.as_ref().err().map(|error| error.to_string())}));
        }
        let result = OwnerResult { #[cfg(feature = "dev-log")] counters: _counters, #[cfg(feature = "dev-log")] correction, #[cfg(feature = "dev-log")] phases };
        let _ = done.send((outcome.map_err(|e| e.to_string()), result));
    });
    let mut converter = gpu::Converter::new(&device, encoding).unwrap_or_else(|e| panic!("{e}"));
    converter.completion = Some(completion.clone());
    let mut readbacks = readback::Readbacks::new(budget);
    readbacks.completion = Some(completion.clone());
    let mut counters = CaptureCounters::default();
    counters.native_texture_bytes_peak = images.native.allocation_bytes();
    counters.still_cpu_bytes_reserved_peak = images.native.cpu_allocation_bytes();
    let mut epochs = vec![mode.clone()];
    let owner = CaptureOwner { retirement: None, retirement_suspends: SuspendWatch::new(worker.suspend_marks()),
        pipeline: Some(dispatcher.pipeline.register(MonitorId(1)).unwrap()), completion, format: FormatState::default(),
        native_capture: None, observations, readbacks,
        video: VideoFeed { target: &mut target, worker: &worker, suspends: SuspendWatch::new(worker.suspend_marks()),
            converter: Some(converter), pending: None, waiting: TimelineWait::default(), pressure: PressureLog::default(),
            #[cfg(feature = "dev-log")] diagnostics: super::super::video_diagnostics::Timings::new("owner_test") },
        output, mode, images: ResourceSlot(Some(images)), painter, device,
        interop: core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().unwrap(),
        selected: &selected, worker: &worker, frame_policy: &policy, topology: &topology, borderless: false,
        png: &png, counters: &mut counters, epochs: &mut epochs, reopen_after: None, reconfiguring: false, frozen_final: None, replacement_hook: None };
    let mut guard = super::super::event_api_tests::ProbeGuard(true);
    test(owner, open, receive, controls, png_gate, live);
    guard.0 = false;
    drop(requests); drop(png);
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
    let mut metadata = readback::fixture_pixels(sequence).metadata;
    metadata.extent = owner.images.extent; metadata.geometry = owner.mode.geometry;
    metadata.source_t_us = SessionTimeUs(current(open).0 - age); metadata.recv_t_us = metadata.source_t_us;
    let approval = owner.frame_policy.current(open.boundary.epoch, current(open)).expect("fixture policy");
    metadata.approval_generation = approval.elevated_visit().map(|_| approval.generation); metadata.coverage = approval.coverage.clone();
    Some((owner.images.native.copy(&source, None).unwrap_or_else(|e| panic!("{e}"))?, metadata))
}
fn wait_gpu(owner: &CaptureOwner<'_>) {
    let until = Instant::now() + Duration::from_secs(5);
    while owner.completion.has_pending() {
        assert!(Instant::now() < until, "completion missed deadline");
        owner.pipeline.as_ref().unwrap().service();
        owner.completion.service().unwrap_or_else(|e| panic!("{e}"));
        if owner.completion.has_pending() { owner.pipeline.as_ref().unwrap().wait(Some(until)); }
    }
}
fn deliver(owner: &mut CaptureOwner<'_>, open: Receipt) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while owner.video.pending.is_some() {
        assert!(Instant::now() < deadline);
        wait_gpu(owner); refresh(owner, open);
        owner.video.deliver(&open, owner.frame_policy, &owner.images.native, owner.video.timeline(open.boundary.epoch),
            Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
    }
}

fn prime_input(owner: &mut CaptureOwner<'_>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline);
        wait_gpu(owner);
        let pending = owner.video.pending.as_ref().unwrap();
        // Readability only: do not call VideoFeed::deliver or send an observation.
        if owner.video.converter.as_mut().unwrap().input(&pending.sample).unwrap_or_else(|e| panic!("{e}")).is_some() { break; }
    }
}
struct UnblockPause { worker: WorkerSession, receipt: Receipt, armed: bool }
impl Drop for UnblockPause {
    fn drop(&mut self) { if self.armed { self.worker.fixture_stop(self.receipt); } }
}

#[test]
#[ignore = "manual E5 production direct/staged/timeline video routes in hardware and software input modes"]
fn e5_capture_three_video_routes() {
    for software in [false, true] {
        for route in 0..3 {
            with_owner(software, false, |mut owner, open, mut receive, _, _| {
                // Establish a fresh, older approval interval before generated content.
                authorize(&owner, open);
                if route == 1 { elevated(&owner, open, 0); }
                let timeline = owner.video.timeline(open.boundary.epoch).unwrap();
                let (first, a) = image(&owner, open, 1, 100_000);
                owner.video.submit(&first, &a, Some(timeline), SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                assert!(owner.video.pending.is_some());
                prime_input(&mut owner);
                assert!(receive.try_recv().is_err());
                assert!(owner.video.pending.is_some());
                // The old result is readable but not delivered. The route must
                // send it before admitting the second conversion.
                let (second, b) = image(&owner, open, 2, 10_000);
                refresh(&owner, open);
                match route {
                    0 => owner.images.publish(second, b.clone(), &owner.painter, &mut owner.video,
                        Some(timeline), SIZE, Instant::now(), owner.counters, &open, owner.frame_policy),
                    1 => {
                        elevated(&owner, open, 50_000);
                        owner.images.native.stage(second, b.clone());
                        let private = owner.frame_policy.current(open.boundary.epoch, current(open));
                        owner.images.release_staged(private.as_ref(), current(open), &owner.painter, &mut owner.video,
                            Some(timeline), SIZE, Instant::now(), owner.counters, &open, owner.frame_policy).unwrap_or_else(|e| panic!("{e}"));
                        assert!(owner.images.native.staged().is_some(), "uncertified elevated pixels published");
                        assert!(receive.try_recv().is_err());
                        elevated(&owner, open, 0);
                        let approval = owner.frame_policy.current(open.boundary.epoch, current(open));
                        owner.images.release_staged(approval.as_ref(), current(open), &owner.painter, &mut owner.video,
                            Some(timeline), SIZE, Instant::now(), owner.counters, &open, owner.frame_policy)
                    }
                    _ => {
                        owner.video.submit(&second, &b, None, SIZE, Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
                        owner.video.release_waiting(timeline, open.boundary.epoch, SIZE, Instant::now(), owner.counters,
                            &open, owner.frame_policy, &owner.images.native)
                    }
                }.unwrap_or_else(|e| panic!("{e}"));
                deliver(&mut owner, open); wait_gpu(&owner);
                let outputs: Vec<_> = std::iter::from_fn(|| receive.try_recv().ok()).collect();
                assert_eq!(outputs.len(), 2, "route={route} software={software}");
                assert_eq!(outputs[0].metadata.id, a.id); assert_eq!(outputs[1].metadata.id, b.id);
                for output in &outputs {
                    match &output.input {
                        super::super::encode::Input::Memory(bytes) => { assert!(software); assert_eq!(bytes.len(), 128 * 64 * 3 / 2); }
                        super::super::encode::Input::Texture(_) => assert!(!software),
                    }
                }
                owner.video.deliver(&open, owner.frame_policy, &owner.images.native, Some(timeline), Instant::now(), owner.counters).unwrap_or_else(|e| panic!("{e}"));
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
        with_owner(true, false, |mut owner, open, mut receive, _, _| {
            authorize(&owner, open);
            if elevated_source { elevated(&owner, open, 0); }
            let (texture, metadata) = image(&owner, open, 1, 0);
            let timeline = owner.video.timeline(open.boundary.epoch);
            owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
                timeline, SIZE, Instant::now(), owner.counters, &open, owner.frame_policy).unwrap_or_else(|e| panic!("{e}"));
            owner.observations.fixture_select(&owner.images.native, &metadata);
            assert!(owner.video.pending.is_some());
            // Close current intake before servicing this already admitted payload.
            let mut active = open;
            if change == 1 {
                active.boundary.epoch = AdmissionEpoch(2);
                owner.worker.fixture_boundary(active, false);
                owner.frame_policy.publish(Some(window()), current(active), active.boundary, true);
            } else if change == 0 { owner.frame_policy.clear(); }
            else {
                prime_input(&mut owner);
                assert!(receive.try_recv().is_err());
                assert!(owner.video.pending.is_some());
                owner.video.target.unavailable.store(true, Ordering::Release);
            }
            let original = owner.video.pending.as_ref().unwrap().deadline;
            let deadline = Instant::now() + Duration::from_secs(5);
            while owner.video.pending.is_some() || owner.readbacks.has_pending() || !owner.observations.drained() || owner.images.thumbnails.has_pending() {
                assert!(Instant::now() < deadline, "capture service did not drain");
                owner.pipeline.as_ref().unwrap().service();
                owner.completion.service().unwrap_or_else(|e| panic!("{e}"));
                owner.service_ready(active, SIZE, Instant::now(), current(active)).unwrap_or_else(|e| panic!("{e}"));
                if let Some(pending) = &owner.video.pending { assert_eq!(pending.deadline, original); }
                if owner.video.pending.is_some() || owner.readbacks.has_pending() || !owner.observations.drained() || owner.images.thumbnails.has_pending() {
                    owner.pipeline.as_ref().unwrap().wait(Some(deadline));
                }
            }
            if change == 0 && !elevated_source {
                let output = receive.try_recv().expect("ordinary payload must survive until temporal repair");
                assert_eq!(output.metadata.id, metadata.id);
                assert_eq!(output.metadata.admission, metadata.admission);
                assert_eq!(output.metadata.approval_generation, metadata.approval_generation);
                assert_eq!(output.metadata.source_t_us, metadata.source_t_us);
                assert_eq!(output.metadata.source_uncertainty_us, metadata.source_uncertainty_us);
                assert!(output.metadata.elevated_visit().is_none());
                drop(output);
                assert!(receive.try_recv().is_err(), "duplicate provisional delivery");
            } else {
                assert!(receive.try_recv().is_err(), "obsolete epoch/elevated permission or unavailable video delivered");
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
        with_owner(true, stage == 2, |mut owner, open, mut receive, controls, gate| {
            authorize(&owner, open);
            let (texture, metadata) = image(&owner, open, 1, 0);
            let timeline = owner.video.timeline(open.boundary.epoch);
            owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
                timeline, SIZE, Instant::now(), owner.counters, &open, owner.frame_policy).unwrap_or_else(|e| panic!("{e}"));
            owner.observations.fixture_select(&owner.images.native, &metadata);
            if stage > 0 {
                owner.observations.work(&owner.device, &owner.images.native, &mut owner.readbacks, owner.png,
                    current(open), Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            }
            let observed_waits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            if let Some(gate) = gate {
                let until = Instant::now() + Duration::from_secs(5);
                loop {
                    assert!(Instant::now() < until, "PNG job did not enter its controlled gate");
                    if gate.observed.try_recv().is_ok() { break; }
                    refresh(&owner, open);
                    owner.pipeline.as_ref().unwrap().service();
                    owner.service_ready(open, SIZE, Instant::now(), current(open)).unwrap_or_else(|e| panic!("{e}"));
                    if gate.observed.try_recv().is_ok() { break; }
                    owner.pipeline.as_ref().unwrap().wait(Some(until));
                }
                assert!(owner.images.native.cpu.used() > 0);
                assert!(!owner.observations.drained());
                let control = owner.worker.clone();
                let waits = observed_waits.clone();
                let mut held = Some(gate);
                let mut original = None;
                owner.observations.fixture_drain_hook(Box::new(move |input, progress| {
                    assert!(!control.fixture_capture_paused(MonitorId(1)), "pause acknowledged while PNG is held");
                    let count = waits.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        original = Some((input, progress));
                        control.fixture_suspend_resume(); // wakes the actual drain wait
                    } else if count == 1 {
                        assert_eq!(original, Some((input, progress)), "repeated drain wake renewed the original bounds");
                        drop(held.take()); // release only AFTER two observed drain waits
                    }
                }));
            }
            // Outcomes delivered before the boundary are not pause publications.
            let _: Vec<_> = std::iter::from_fn(|| receive.try_recv().ok()).collect();
            let mut cutoff = open.boundary; cutoff.time = current(open);
            let closed = Receipt { boundary: cutoff, ..open };
            owner.worker.fixture_boundary(closed, true);
            if stopping {
                let root = owner.worker.config().output_root().to_owned();
                owner.worker.fixture_stop(closed);
                owner.finish(Ok(Some(cutoff))).unwrap_or_else(|e| panic!("{e}"));
                if stage == 2 { assert!(observed_waits.load(Ordering::SeqCst) >= 2); }
                assert_eq!(std::fs::read_dir(root.join("raw/images")).unwrap().count(), 1,
                    "Stop must finish the selected image from each pending stage");
                return;
            }
            let control = owner.worker.clone();
            let reopened = Receipt { boundary: AdmissionBoundary { epoch: AdmissionEpoch(2), time: cutoff.time,
                qpc: clock::qpc().unwrap_or_else(|e| panic!("{e}")) }, ..open };
            // Use the real finish_pause wake, not a sleep-based test release.
            let resume = thread::spawn(move || {
                let mut guard = UnblockPause { worker: control.clone(), receipt: closed, armed: true };
                let until = Instant::now() + Duration::from_secs(8);
                while !control.fixture_capture_paused(MonitorId(1)) {
                    controls.recv_timeout(until.saturating_duration_since(Instant::now())).expect("capture pause acknowledgement");
                }
                control.fixture_boundary(reopened, false);
                guard.armed = false;
            });
            assert!(owner.on_pause(cutoff).unwrap_or_else(|e| panic!("{e}")));
            resume.join().unwrap();
            if stage == 2 { assert!(observed_waits.load(Ordering::SeqCst) >= 2); }
            // Remove the test observer before the independent final stop below.
            owner.observations.fixture_drain_hook(Box::new(|_, _| {}));
            assert!(!owner.completion.has_pending());
            assert!(owner.video.pending.is_none());
            assert!(!owner.readbacks.has_pending());
            assert!(owner.observations.drained());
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
    with_owner(false, false, |mut owner, open, _, _, _| {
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
        owner.format.pending = Some(PendingFormat { retired_raw_since: None, reply: result, probe_device: None });
        let mut intake = Intake::new(owner.worker);
        assert!(owner.on_format_reply(None, None, &mut intake).unwrap_or_else(|e| panic!("{e}")).is_none());
        assert!(owner.format.pending.is_some(), "format reply consumed before old registrations retired");
        owner.retire_destinations().unwrap_or_else(|e| panic!("{e}"));
        owner.on_format_reply(None, None, &mut intake).unwrap_or_else(|e| panic!("{e}"));
        assert!(owner.format.pending.is_none());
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
#[ignore = "manual E5 policy contention leaves approval pending while real readback/thumbnail/PNG progress"]
fn e5_capture_pending_approval_services_other_work() {
    with_owner(true, true, |mut owner, open, mut receive, _, gate| {
        authorize(&owner, open); elevated(&owner, open, 0);
        let (texture, metadata) = image(&owner, open, 1, 10_000);
        let timeline = owner.video.timeline(open.boundary.epoch);
        owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
            timeline, SIZE, Instant::now(), owner.counters, &open, owner.frame_policy).unwrap_or_else(|e| panic!("{e}"));
        owner.observations.fixture_select(&owner.images.native, &metadata);
        let original = owner.video.pending.as_ref().unwrap().deadline;
        let now = current(open);
        let source = Admitted { receipt: open, wgc_time_100ns: 1, source_time: now,
            dequeued_time: now, recv_time: now };
        let until = SessionTimeUs(now.0 + MAX_POLICY_CONTENTION_US);
        let policy = owner.frame_policy;
        let gate = gate.unwrap();
        policy.fixture_with_write(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut encoding = false;
            loop {
                assert!(Instant::now() < deadline);
                assert!(matches!(approval_decision(policy, &source, until, current(open), &mut AdmissionLog::default()), ApprovalDecision::Waiting));
                owner.pipeline.as_ref().unwrap().service();
                owner.service_ready(open, SIZE, Instant::now(), current(open)).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(owner.video.pending.as_ref().unwrap().deadline, original);
                assert!(receive.try_recv().is_err());
                encoding |= gate.observed.try_recv().is_ok();
                if encoding && !owner.readbacks.has_pending() && !owner.images.thumbnails.has_pending() { break; }
                owner.pipeline.as_ref().unwrap().wait(Some(deadline));
            }
            assert!(owner.images.native.cpu.used() > 0);
        });
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(5);
        while owner.video.pending.is_some() || !owner.observations.drained() {
            assert!(Instant::now() < deadline);
            refresh(&owner, open);
            owner.pipeline.as_ref().unwrap().service();
            owner.service_ready(open, SIZE, Instant::now(), current(open)).unwrap_or_else(|e| panic!("{e}"));
            if owner.video.pending.is_some() || !owner.observations.drained() { owner.pipeline.as_ref().unwrap().wait(Some(deadline)); }
        }
        assert_eq!(std::iter::from_fn(|| receive.try_recv().ok()).count(), 1);
        wait_gpu(&owner);
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
}

#[test]
#[ignore = "manual E5 elevated permission revoked while a real PNG job owns the pixels"]
fn e5_capture_revoked_png_cannot_publish() {
    with_owner(true, true, |mut owner, open, mut receive, _, gate| {
        authorize(&owner, open); elevated(&owner, open, 0);
        let (texture, metadata) = image(&owner, open, 1, 10_000);
        let timeline = owner.video.timeline(open.boundary.epoch);
        owner.images.publish(texture, metadata.clone(), &owner.painter, &mut owner.video,
            timeline, SIZE, Instant::now(), owner.counters, &open, owner.frame_policy).unwrap_or_else(|e| panic!("{e}"));
        owner.observations.fixture_select(&owner.images.native, &metadata);
        let gate = gate.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline);
            owner.pipeline.as_ref().unwrap().service();
            // Deliberately keep video uncollected; only still/thumbnail consumers
            // progress before revocation, then normal capture service sees it.
            owner.readbacks.poll(&owner.images.native, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            owner.observations.work(&owner.device, &owner.images.native, &mut owner.readbacks, owner.png,
                current(open), Instant::now()).unwrap_or_else(|e| panic!("{e}"));
            if gate.observed.try_recv().is_ok() { break; }
            owner.pipeline.as_ref().unwrap().wait(Some(deadline));
        }
        assert!(owner.images.native.cpu.used() > 0);
        owner.frame_policy.restrict_elevated(metadata.elevated_visit().unwrap(), open.clock.origin_qpc);
        assert!(!metadata.covered());
        drop(gate);
        while !owner.observations.drained() || owner.video.pending.is_some() {
            assert!(Instant::now() < deadline);
            owner.pipeline.as_ref().unwrap().service();
            owner.service_ready(open, SIZE, Instant::now(), current(open)).unwrap_or_else(|e| panic!("{e}"));
            if !owner.observations.drained() || owner.video.pending.is_some() { owner.pipeline.as_ref().unwrap().wait(Some(deadline)); }
        }
        assert!(receive.try_recv().is_err());
        assert_eq!(std::fs::read_dir(owner.worker.config().output_root().join("raw/images")).unwrap().count(), 0);
        wait_gpu(&owner);
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
}

/// Used by the real WGC fixture with a move-only source lease. These are the
/// same Intake transitions called by CaptureOwner::run, not a copied model.
pub(in crate::platform::windows) fn cancel_source_approval(frame: wgc::BorrowedFrame, change: u8) {
    let worker = WorkerSession::still_fixture(std::env::temp_dir());
    let mut intake = Intake::new(&worker);
    let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: clock::frequency().unwrap_or_else(|e| panic!("{e}")) };
    let open = Receipt { clock, qpc: frame.received(), boundary: AdmissionBoundary {
        epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) }, tick_anchor: None };
    let stamp = clock.time(frame.received()).unwrap();
    intake.approval = Some(ApprovalPending { borrowed: frame, until: SessionTimeUs(stamp.0 + MAX_POLICY_CONTENTION_US),
        frame: Admitted { receipt: open, wgc_time_100ns: 1, source_time: stamp, dequeued_time: stamp, recv_time: stamp },
        #[cfg(feature = "dev-log")]
        wait: super::super::video_diagnostics::Timings::new("pending_source_test").span(super::super::video_diagnostics::Stage::CaptureApprovalWait),
    });
    intake.observe_admission(&Admission::Open(open));
    assert!(intake.approval.is_some());
    match change {
        0 => intake.observe_admission(&Admission::Closed(Some(open.boundary))), // Pause
        1 => intake.observe_admission(&Admission::Closed(None)), // Stop
        2 => intake.cancel_approval(), // format/lost item
        _ => intake.observe_admission(&Admission::Open(Receipt { boundary: AdmissionBoundary {
            epoch: AdmissionEpoch(2), ..open.boundary }, ..open })),
    }
    assert!(intake.approval.is_none());
}


#[cfg(feature = "dev-log")]
#[test]
#[ignore = "manual E5 selection diagnostics: interval mismatch versus released payload; real native frame"]
fn e5_history_selection_diagnostics() {
    with_owner(true, false, |mut owner, open, _, _, _| {
        authorize(&owner, open);
        let (texture, metadata) = image(&owner, open, 1, 100_000);
        owner.images.native.remember(texture, metadata.clone());
        let interval = super::super::still_time::Interval { geometry: metadata.geometry.id,
            capture: metadata.id.epoch, admission: metadata.admission, approval: metadata.approval_generation,
            elevated_visit: metadata.elevated_visit() };
        let adjustment = super::super::still_time::Adjustment::from_receipt(current(open), None).unwrap();
        // Ordinary payloads survive a generation change until temporal repair;
        // a different admission must still be rejected by the same selector.
        let mut later_generation = interval;
        later_generation.approval = crate::capture::frame::ApprovalGeneration(interval.approval.0 + 1);
        assert!(super::super::still_time::preceding(&owner.images.native, later_generation, adjustment, (60, 1)).before.is_ok());
        let mut mismatch = interval;
        mismatch.admission = AdmissionEpoch(interval.admission.0 + 1);
        let mut holds = native::Holds::new(owner.readbacks.budget().clone());
        let output = crate::devlog::capture_fixture(|| {
            let pair = super::super::still_time::preceding(&owner.images.native, mismatch, adjustment, (60, 1));
            assert!(matches!(pair.before, Err(super::super::still_time::Missing::NoEligibleFrame)));
            let pair = super::super::still_time::preceding(&owner.images.native, interval, adjustment, (60, 1));
            let frame = pair.before.unwrap();
            frame.note_release("diagnostic_fixture_release".to_owned());
            frame.release_native();
            // A second reason cannot overwrite the first shared-reference release.
            frame.note_release("must_not_replace".to_owned());
            assert!(holds.retain(frame, super::super::still_png::Priority::BeforeSeen).is_none());
        });
        assert!(output.contains("reject_admission=1"));
        assert!(output.contains("candidate=true candidate_native=true"));
        assert!(output.contains("result=payload_unavailable"));
        assert!(output.contains("diagnostic_fixture_release"));
        assert!(!output.contains("must_not_replace"));
        assert!(!output.contains("source_t_us="));
        assert!(!output.contains("frame_id="));
        drop(holds);
        owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
    });
}


#[cfg(feature = "dev-log")]
#[path = "integration_tests/joint.rs"]
pub(super) mod joint;
