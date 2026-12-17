//! Exercise shipping direct intake and wait with synthetic slot clocks and native inputs.
use super::*;
use super::super::{live_repair::Withdrawals, pipeline::Wake};
use crate::capture::frame::{CaptureColor, FrameExtent, MonitorGeometry};
use crate::protocol::{CaptureEpoch, FrameId, FrameSequence, GeometryEpoch, GeometryId, PhysicalRect};

fn frame(source: i64) -> Observation {
    let id = MonitorId(1);
    let at = SessionTimeUs(source);
    Observation {
        withdrawn: false, input: encode::Input::Memory(Arc::from([0_u8; 6])),
        metadata: FrameMetadata {
            capture_source: crate::package::metadata::SelectedSourceKind::Ordinary,
            id: FrameId { monitor: id, epoch: CaptureEpoch(1), sequence: FrameSequence(source as u64) },
            geometry: MonitorGeometry { id: GeometryId { monitor: id, epoch: GeometryEpoch(1) },
                bounds: PhysicalRect::new(0, 0, 2, 2).unwrap(), dpi_x: None, dpi_y: None },
            admission: AdmissionEpoch(1), approval_generation: None, source_t_us: at,
            recv_t_us: at, source_uncertainty_us: None, color: CaptureColor::Sdr,
            extent: FrameExtent::new(2, 2).unwrap(),
        },
        available: at, change: None,
    }
}

struct Trial<'a> {
    s: Selection<'a>,
    tx: channel::Sender<Observation>,
    wake: Arc<Wake>,
    epoch: AdmissionEpoch, geometry: GeometryEpoch,
    counters: VideoCounters,
    active: Withdrawals,
}

fn trial(run: impl FnOnce(&mut Trial<'_>)) {
    let wake = Arc::<Wake>::default();
    let (tx, mut rx) = channel::channel(wake.clone());
    let s = Selection { receive: &mut rx, wake: &wake, future: None,
        candidate: None, previous: None, missing: false };
    let mut t = Trial { s, tx, wake: wake.clone(), epoch: AdmissionEpoch(1), geometry: GeometryEpoch(1),
        counters: VideoCounters::default(), active: Withdrawals::default() };
    run(&mut t);
}

impl Trial<'_> {
    fn feed(&self, times: &[i64]) {
        for &at in times { self.tx.send(frame(at)); }
    }

    fn revoke(&mut self, at: i64) {
        let id = frame(at).metadata.id;
        self.active.insert(id, SessionTimeUs(at));
        let s = &mut self.s;
        for f in s.previous.iter_mut().chain(s.candidate.iter_mut())
            .chain(s.future.iter_mut()) {
            if f.metadata.id == id { f.withdrawn = true; }
        }
    }

    fn collect(&mut self, start: i64, end: i64, before: i64) {
        let geometry = self.geometry;
        let accepts = |f: &Observation| !f.withdrawn && f.metadata.geometry.id.epoch == geometry;
        self.s.collect(self.epoch, SessionTimeUs(start), SessionTimeUs(end),
            SessionTimeUs(before), &self.active, accepts, &mut self.counters);
        if self.s.candidate.as_ref().is_some_and(|f| !accepts(f)) { self.s.candidate = None; }
    }

    // Synthetic slot clock. None means a gap, Some carries source identity and repeat flag.
    fn slot(&mut self, start: i64, end: i64, before: i64) -> Option<(u64, bool)> {
        self.collect(start, end, before);
        let repeated = self.s.candidate.is_none();
        if let Some(f) = self.s.candidate.take() { self.s.previous = Some(f); }
        if self.s.previous.as_ref().is_some_and(|f| f.withdrawn || f.available.0 >= before) {
            self.s.previous = None;
        }
        self.s.previous.as_ref().map(|f| (f.metadata.id.sequence.0, repeated))
    }
}

#[test]
fn r17_selection_rates_lag_repeats_and_overflow() {
    for fps in [15i64, 30, 60] {
        let edge = |i: i64| i * 1_000_000 / fps;
        for n in [1i64, 2, 3, 5, 10, 13] {
            trial(|t| {
                t.feed(&[1]);
                assert_eq!(t.slot(0, edge(1), edge(1)), Some((1, false)));
                for i in 1..=n { t.feed(&[edge(i) + 1]); }
                let evicted = (n - channel::CAPACITY as i64).max(0);
                assert_eq!(t.s.receive.counts().evicted, evicted as u64);
                let mut repeats = 0;
                let mut fresh = 0;
                let before = edge(n + 1);
                for i in 1..=n {
                    let row = t.slot(edge(i), edge(i+1), before).unwrap();
                    if row.1 { repeats += 1; } else { fresh += 1; }
                    let expected = if i <= evicted { (1, true) } else { ((edge(i)+1) as u64, false) };
                    assert_eq!(row, expected);
                }
                eprintln!("PERF_LAST phase=video_select mode=shipping fps={fps} offered={n} lag_us={} fifo_evicted={evicted} fresh={fresh} repeats={repeats} lost_after_receive={}",
                    before-edge(2), n-evicted-fresh);
                assert_eq!(fresh + repeats, n);
                assert_eq!(fresh, n-evicted);
                assert_eq!(t.slot(before, edge(n+2), edge(n+3)), Some(((edge(n)+1) as u64, true)));
            });
        }
    }
}

#[test]
fn r17_selection_newest_boundary_and_late() {
    trial(|t| {
        t.feed(&[30, 99]);
        t.collect(0, 100, 101);
        assert_eq!(t.counters.frames_superseded, 1);
        t.feed(&[100, 199]);
        assert_eq!(t.slot(0, 100, 201), Some((99, false)));
        assert_eq!(t.s.future.as_ref().unwrap().metadata.source_t_us.0, 100);
        assert_eq!(t.slot(100, 200, 201), Some((199, false)));
        t.feed(&[199, 300]);
        assert_eq!(t.slot(200, 300, 301), Some((199, true)));
        assert_eq!(t.counters.arrived_after_decision, 1);
        t.tx.close();
        assert_eq!(t.slot(300, 400, 401), Some((300, false)));
        assert!(t.s.missing);
    });
}

#[test]
fn r17_selection_stop_cutoff_and_availability() {
    for (source, available, keep) in [(49,49,true), (49,50,false), (49,51,false), (50,50,false)] {
        trial(|t| {
            let mut f = frame(source);
            f.available = SessionTimeUs(available);
            t.tx.send(f);
            t.collect(0, 100, 110);
            assert!(t.s.candidate.is_some());
            assert_eq!(t.slot(0, 50, 50).is_some(), keep);
        });
    }
}

#[test]
fn r17_selection_pause_resume_format_and_future() {
    for change in [false, true] {
        trial(|t| {
            t.feed(&[20]);
            assert_eq!(t.slot(0, 50, 51), Some((20, false)));
            let mut later = frame(110);
            later.metadata.admission = AdmissionEpoch(2);
            later.metadata.geometry.id.epoch = GeometryEpoch(2);
            t.tx.send(later);
            t.collect(50, 100, 121);
            assert!(t.s.future.is_some());
            let mut next = frame(210);
            next.metadata.admission = AdmissionEpoch(2);
            next.metadata.geometry.id.epoch = GeometryEpoch(2);
            t.tx.send(next);
            if change {
                t.s.future = t.s.before_format_change(t.epoch);
            } else {
                t.s.retain_later(t.epoch, &mut t.counters.frames_other_epoch, &t.active);
            }
            t.s.previous = None;
            t.s.candidate = None;
            t.epoch = AdmissionEpoch(2);
            t.geometry = GeometryEpoch(2);
            assert_eq!(t.slot(100, 200, 220), Some((110, false)));
            assert_eq!(t.slot(200, 300, 320), Some((210, false)));
            let mut wrong_size_epoch = frame(310);
            wrong_size_epoch.metadata.admission = t.epoch;
            t.tx.send(wrong_size_epoch);
            assert_eq!(t.slot(300, 400, 420), Some((210, true)));
            assert_eq!(t.counters.frames_rejected, 1);
        });
    }
}

#[test]
fn r17_selection_withdrawal_held_and_queued() {
    trial(|t| {
        t.feed(&[20, 110]);
        t.collect(0, 100, 120);
        t.revoke(20);
        t.revoke(110);
        assert_eq!(t.slot(0, 100, 130), None);
        t.feed(&[150]);
        t.revoke(150);
        assert_eq!(t.slot(100, 200, 220), None);
        t.feed(&[210]);
        assert_eq!(t.slot(200, 300, 320), Some((210, false)));
        t.revoke(210);
        assert_eq!(t.slot(300, 400, 420), None);
    });
    // Diagnostic only: force a sweep while the slot is still outstanding.
    // This is a counterexample probe, not a production timeout schedule.
    trial(|t| {
        t.feed(&[80]);
        t.revoke(80);
        t.active.expire(SessionTimeUs(81));
        let selected = t.slot(0, 100, 60_000_082);
        eprintln!("PERF_LAST phase=video_expired_probe mode=shipping selected_withdrawn={} synthetic_age_us=60000002", selected.is_some());
    });
}

#[test]
fn r17_selection_wait_nonempty_and_control() {
    trial(|t| {
        t.wake.bind();
        t.feed(&[110, 210]);
        t.collect(0, 100, 220);
        assert!(t.s.future.is_some());
        assert_eq!(t.s.receive.depth(), 1);
        let _ = t.wake.take();
        let start = Instant::now();
        let end = start + Duration::from_millis(32);
        let mut polls = 0u64;
        while Instant::now() < end {
            let deadline = Some(end.min(Instant::now() + Duration::from_millis(1)));
            t.s.wait(deadline);
            polls += 1;
        }
        let elapsed = start.elapsed().as_micros();
        // A control lane shares the existing video wake; the data head stays put.
        let (send, mut control) = channel::channel::<Instant>(t.wake.clone());
        let delay = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                send.send(Instant::now());
            });
            let limit = Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(at) = control.try_recv() { break at.elapsed().as_micros(); }
                assert!(Instant::now() < limit, "control wake missed");
                t.s.wait(Some(limit));
            }
        });
        eprintln!("PERF_LAST phase=video_wait mode=shipping shared_wake=true wall_us={elapsed} passes={polls} control_us={delay}");
        assert_eq!(t.slot(100, 200, 300), Some((110,false)));
        assert_eq!(t.slot(200, 300, 400), Some((210,false)));
    });
}

fn distribution(mut times: Vec<u128>) -> String {
    times.sort_unstable();
    let n = times.len();
    let p = |v: usize| times[(n*v).div_ceil(100)-1];
    format!("n={n} p50_us={} p95_us={} max_us={}", p(50), p(95), p(100))
}

#[test]
fn r17_selection_elapsed_and_grace() {
    for lag in [0u64, 20, 100] {
        trial(|t| {
            let mut times = Vec::new();
            for i in 0..10 {
                let start = i*100;
                let begin = Instant::now();
                if i == 0 { t.feed(&[start+20]); }
                t.feed(&[start+120]);
                if lag != 0 { std::thread::sleep(Duration::from_millis(lag)); }
                let resume = Instant::now();
                let row = t.slot(start, start+100, start+150);
                times.push((begin.elapsed().as_micros(), resume.elapsed().as_micros()));
                assert!(t.s.future.is_some());
                assert_eq!(row, Some(((start+20) as u64,false)));
            }
            eprintln!("PERF_LAST phase=video_wait_slot mode=shipping hold_ms={lag} trigger_to_selection {} after_resume {}",
                distribution(times.iter().map(|x| x.0).collect()), distribution(times.iter().map(|x| x.1).collect()));
        });
    }
    trial(|t| {
        t.feed(&[10_000]);
        let end = 33_333;
        let due = end + 99_999;
        for now in [end, due-1, due] {
            t.collect(0, end, now);
            let wait = t.s.future.is_none() && !t.s.missing && now < due;
            assert_eq!(wait, now != due);
            assert!(t.s.candidate.is_some());
        }
    });
}

// Real D3D11 conversion, no WGC or camera. Limit probes use the production
// converter's actual allocations. No pool size is substituted by this fixture.
use super::super::{com_apartment, event_api_tests, mf, pixels};
use windows::Win32::Graphics::{Direct3D11::{ID3D11Device, ID3D11Texture2D},
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM};

fn source(device: &ID3D11Device, size: [u32;2]) -> ID3D11Texture2D {
    let [w,h] = size;
    let texture = pixels::texture(device, w,h,DXGI_FORMAT_B8G8R8A8_UNORM,0,false)
        .unwrap_or_else(|e| panic!("{e}"));
    let data = vec![128u8; (w*h*4) as usize];
    unsafe { device.GetImmediateContext().unwrap().UpdateSubresource(
        &texture, 0, None, data.as_ptr().cast(), w*4, 0); }
    texture
}

fn convert(c: &mut gpu::Converter, src: &ID3D11Texture2D, size: [u32;2])
    -> Option<(encode::Input, Instant)> {
    let sample = c.submit(src, size[0] as i32, size[1] as i32).unwrap_or_else(|e| panic!("{e}"))?;
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        if c.ready(&sample).unwrap_or_else(|e| panic!("{e}"))
            && let std::task::Poll::Ready(result) = c.input(&sample).unwrap_or_else(|e| panic!("{e}")) {
            return result.map(|input| (input, sample.timing.ready_at()));
        }
        assert!(Instant::now() < limit, "conversion timeout");
        std::thread::yield_now();
    }
}

#[test]
#[ignore = "Windows D3D11 NV12 texture and software buffer pressure"]
fn r17_selection_native_pool_pressure() {
    let _apt = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _mf = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    let device = event_api_tests::device();
    let size = [1920,1080];
    let src = source(&device, size);
    let format = gpu::VideoFormat::fit(size,size[0],30).unwrap_or_else(|e| panic!("{e}"));
    for software in [false,true] {
        for held in [0, encode::MAX_INPUTS] {
            let mut c = gpu::Converter::new(&device, gpu::Encoding { format, software })
                .unwrap_or_else(|e| panic!("{e}"));
            // Hold actual inputs to simulate a codec retaining its full allowance.
            let leases: Vec<_> = (0..held).map(|_| convert(&mut c,&src,size).unwrap().0).collect();
            trial(|t| {
                let mut pressure = 0;
                let mut peak = 0;
                let mut accepted = Vec::new();
                for i in 0..16i64 {
                    let Some((input,_)) = convert(&mut c,&src,size) else { pressure += 1; continue };
                    let mut f = frame(i*100+10);
                    f.input = input;
                    accepted.push(f.metadata.id.sequence.0);
                    t.tx.send(f);
                    peak = peak.max(t.s.receive.depth());
                }
                let evicted = t.s.receive.counts().evicted as usize;
                let mut fresh = Vec::new();
                let mut gaps = 0;
                let mut repeats = 0;
                for i in 0..16i64 {
                    match t.slot(i*100, (i+1)*100, 1700) {
                        Some((id,false)) => { assert_eq!(id, (i*100+10) as u64); fresh.push(id); }
                        Some((_,true)) => repeats += 1,
                        None => gaps += 1,
                    }
                }
                let internal = accepted.len()-evicted-fresh.len();
                eprintln!("PERF_LAST phase=video_native_pool mode=shipping software={software} held={held} offered=16 peak_waiting={peak} pressure={pressure} fifo_evicted={evicted} lost_after_receive={internal} fresh={} gaps={gaps} repeats={repeats}",fresh.len());
                assert_eq!(pressure + accepted.len(), 16);
                assert_eq!(fresh.len()+gaps+repeats,16);
                assert_eq!(fresh.as_slice(), &accepted[evicted..]);
                assert!(convert(&mut c,&src,size).is_some(), "pool failed to recover");
            });
            drop(leases);
        }
    }
}

#[test]
#[ignore = "Windows real 4K software H.264, D3D11, MF"]
fn r17_selection_native_ready_to_input() {
    let _apt = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _mf = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    let device = event_api_tests::device();
    let size = [3840,2160];
    let src = source(&device,size);
    let format = gpu::VideoFormat::fit(size,size[0],15).unwrap_or_else(|e| panic!("{e}"));
    // Same 30 distinct fresh observations in each run, delivered two at a time.
    for run in 1..=2 {
        let mut c = gpu::Converter::new(&device, gpu::Encoding { format, software:true })
            .unwrap_or_else(|e| panic!("{e}"));
        trial(|t| {
            let mut slot = 0i64;
            let mut ready = VecDeque::new();
            let edge = |i:i64| i*1_000_000/15;
            let times = encode::mf_input::run_native(size, "direct", || {
                if slot % 2 == 0 {
                    for i in [slot,slot+1] {
                        let (input, at) = convert(&mut c,&src,size).expect("pool pressure on paired delivery");
                        let mut f = frame(edge(i)+1);
                        f.input = input;
                        t.tx.send(f);
                        ready.push_back(at);
                    }
                }
                let row = t.slot(edge(slot),edge(slot+1),edge(slot+2));
                assert_eq!(row, Some(((edge(slot)+1) as u64,false)));
                slot += 1;
                // The native fixture checks that all inputs are released at finish.
                let input = t.s.previous.take().unwrap().input;
                (input, ready.pop_front().unwrap())
            }).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(slot,30);
            assert_eq!(times.len(),30);
            assert!(ready.is_empty() && t.s.receive.is_empty() && t.s.future.is_none());
            eprintln!("PERF_LAST phase=video_native_h264 mode=shipping run={run} width=3840 fps=15 ready_to_input {}",distribution(times));
        });
    }
}

#[test]
fn r17_selection_format_same_admission() {
    trial(|t| {
        t.feed(&[10,110]);
        assert_eq!(t.slot(0,100,120),Some((10,false)));
        let mut replacement = frame(150);
        replacement.metadata.geometry.id.epoch = GeometryEpoch(2);
        replacement.metadata.geometry.bounds = PhysicalRect::new(0,0,4,2).unwrap();
        replacement.metadata.extent = FrameExtent::new(4,2).unwrap();
        replacement.input = encode::Input::Memory(Arc::from([0_u8;12]));
        t.tx.send(replacement);
        // Rebuilding the encoder clears old selection and starts a new slot grid.
        t.s.previous = None;
        t.s.future = t.s.before_format_change(t.epoch);
        assert!(t.s.future.is_none());
        t.s.candidate = None;
        t.geometry = GeometryEpoch(2);
        assert_eq!(t.slot(100,166,200),Some((150,false)));
        assert_eq!(t.slot(166,233,260),Some((150,true)));
    });
}
