//! NV12 input to the software encoder. Serial transfers isolate Map from pacing.
use super::*;
use crate::platform::windows::{encode, gpu_completion, pipeline};
use std::task::Poll;
use crate::platform::windows::pixels::{Packing, PackTiming};

const ROUNDS: usize = 8;
const BLOCK: usize = 16;

#[derive(Default)]
struct Results {
    packing: Vec<PackTiming>,
    busy: u64,
    retried: u64,
    max_retries: u64,
    rearmed: u64,
    to_ready: Vec<u128>,
    ready_to_input: Vec<u128>,
    total: Vec<u128>,
    dispatch: Vec<u128>,
}

fn download(converter: &mut gpu::Converter, source: &ID3D11Texture2D, size: SizeInt32,
    route: &pipeline::Owner, stats: &mut Results) -> (encode::Input, Instant)
{
    let start = Instant::now();
    let deadline = start + Duration::from_secs(3);
    let sample = converter.submit(source, size.Width, size.Height)
        .unwrap_or_else(|e| panic!("{e}")).expect("single software conversion slot");
    let mut first_ready = None;
    let mut queued = false;
    loop {
        assert!(Instant::now() < deadline, "NV12 input deadline");
        route.service();
        if converter.ready(&sample).unwrap_or_else(|e| panic!("{e}")) {
            let ready = *first_ready.get_or_insert_with(Instant::now);
            match converter.input(&sample).unwrap_or_else(|e| panic!("{e}")) {
                Poll::Ready(Some(input)) => {
                    let end = Instant::now();
                    assert!(end < deadline);
                    if converter.fixture_packing.is_some() {
                        stats.packing.push(converter.fixture_pack_time.take().expect("NV12 packing sample"));
                    }
                    assert_eq!(queued, converter.downloads.is_some());
                    stats.to_ready.push(ready.duration_since(start).as_micros());
                    stats.ready_to_input.push(end.duration_since(ready).as_micros());
                    stats.total.push(end.duration_since(start).as_micros());
                    return (input, sample.timing.ready_at());
                }
                Poll::Pending => {
                    // A busy Map replaces the ready ticket. A queued CPU copy retains it.
                    if !queued && sample.ticket_ready() == Some(true) {
                        assert!(converter.downloads.is_some());
                        queued = true;
                        stats.dispatch.push(ready.elapsed().as_micros());
                    }
                }
                Poll::Ready(_) => panic!("missing NV12 memory input"),
            }
        }
        route.wait(Some(deadline));
    }
}

pub(in crate::platform::windows::monitor) fn sources(device: &ID3D11Device, size: SizeInt32) -> [ID3D11Texture2D; 2] {
    let (w,h) = (size.Width as u32, size.Height as u32);
    let context = unsafe { device.GetImmediateContext().unwrap() };
    [0usize, 1].map(|phase| {
        let image = pixels::texture(device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false)
            .unwrap_or_else(|e| panic!("{e}"));
        let mut bytes = vec![0u8; (w * h * 4) as usize];
        for (y, row) in bytes.chunks_exact_mut(w as usize * 4).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let red = (x / 64 + y / 32 + phase) % 2 == 0;
                pixel.copy_from_slice(if red { &[0, 0, 255, 255] } else { &[255, 0, 0, 255] });
            }
        }
        unsafe { context.UpdateSubresource(&image, 0, None, bytes.as_ptr().cast(), w * 4, 0); }
        image
    })
}

#[test]
#[ignore = "Windows D3D11 software-encoder input comparison, 1080p and 4K"]
fn gpu_nv12_map_comparison() {
    compare(&[("T1", Packing::C4), ("T2", Packing::C4)], false);
}

#[test]
#[ignore = "Windows D3D11 software NV12 packing comparison, 1080p and 4K"]
fn gpu_nv12_copy_comparison() {
    compare(&[("C1", Packing::C1), ("C2", Packing::C2),
        ("C3", Packing::C3), ("C4", Packing::C4)], true);
}

fn compare(cases: &[(&str, Packing)], copying: bool) {
    let label = if copying { "PERF_GPU_NV12_COPY" } else { "PERF_GPU_NV12" };
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _runtime = (!copying).then(|| crate::platform::windows::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}")));
    let device = event_api_tests::device();
    for size in [SizeInt32 { Width: 1920, Height: 1080 }, UHD] {
        let (w, h) = (size.Width as u32, size.Height as u32);
        let y_bytes = (w * h) as usize;
        let textures = sources(&device, size);
        let format = gpu::VideoFormat::fit([w, h], w, 15).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(format.encoded, [w, h]);
        let id = MonitorId(1);
        let dispatcher = pipeline::Dispatcher::start([id].into_iter()).unwrap();
        let route = dispatcher.pipeline.register(id).unwrap();
        let notify = dispatcher.pipeline.notifier();
        let events = gpu_completion::Owner::new(notify.clone());
        let mut reference: [Vec<u8>; 2] = Default::default();
        for queued in [false, true] {
            println!("{label}_BEGIN width={w} queued={queued}");
            std::thread::scope(|scope| {
                // Drop all senders here before the scoped worker is joined.
                let mut converter = gpu::Converter::new(&device, gpu::Encoding { format, software:true })
                    .unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(converter.conversion_limit(), 1);
                converter.completion = Some(events.clone());
                if queued {
                    let (send, jobs) = readback::download_queue(1).unwrap_or_else(|e| panic!("{e}"));
                    scope.spawn(move || readback::fixture_download_worker(jobs));
                    converter.downloads = Some((send, notify.clone()));
                }
                if !copying && !queued {
                    // Independent C4 reference outside all measured blocks.
                    converter.fixture_packing = Some(Packing::C4);
                    for i in 0..2 {
                        let (encode::Input::Memory(bytes), _) = download(&mut converter, &textures[i], size,
                            &route, &mut Results::default()) else { panic!("missing NV12 reference") };
                        reference[i] = bytes.to_vec();
                        let (u, v) = (bytes[y_bytes], bytes[y_bytes+1]);
                        assert!(if i == 0 { v > u } else { u > v });
                    }
                }
                let mut stats: Vec<_> = cases.iter().map(|_| Results::default()).collect();
                for round in 0..=ROUNDS {
                    for pass in 0..cases.len() {
                        let mode = if round == 0 { pass } else { (round + pass) % cases.len() };
                        let (case, packing) = cases[mode];
                        let t2 = case != "T1";
                        converter.fixture_packing = copying.then_some(packing);
                        converter.fixture_nv12_t1 = !t2;
                        let mut warm = Results::default();
                        let result = if round == 0 { &mut warm } else { &mut stats[mode] };
                        let count = if round == 0 { 4 } else { BLOCK };
                        events.fixture_measure();
                        gpu_diagnostics::fixture_begin(true);
                        for i in 0..count {
                            let index = i % 2;
                            let (input, _) = download(&mut converter, &textures[index], size, &route, result);
                            let bytes = match input {
                                encode::Input::Nv12(frame) if !copying => {
                                    frame.verify(&reference[index]);
                                    continue;
                                }
                                encode::Input::Memory(bytes) if copying => bytes,
                                _ => panic!("wrong NV12 destination"),
                            };
                            assert_eq!(bytes.len(), y_bytes + y_bytes / 2);
                            if reference[index].is_empty() {
                                assert!(!queued && mode == 0 && round == 0);
                                reference[index] = bytes.to_vec();
                                // BT.709 red and blue must have different Y and opposite UV dominance.
                                let (u,v) = (bytes[y_bytes], bytes[y_bytes+1]);
                                assert!(if index == 0 { v > u } else { u > v });
                            }
                            let (y, uv) = bytes.split_at(y_bytes);
                            let (ref_y, ref_uv) = reference[index].split_at(y_bytes);
                            assert!(y == ref_y, "NV12 luma mismatch");
                            assert!(uv == ref_uv, "NV12 chroma mismatch");
                        }
                        let maps = gpu_diagnostics::fixture_end().nv12;
                        let [conversion, thumb, still] = events.fixture_take();
                        assert!(thumb.is_empty() && still.is_empty() && !events.has_pending());
                        assert_eq!(maps.frames, count as u64);
                        let rearmed = conversion.len().checked_sub(count).unwrap() as u64;
                        assert_eq!(rearmed, if t2 { maps.busy_pairs } else { maps.busy });
                        result.rearmed += rearmed;
                        result.retried += maps.retried;
                        result.busy += maps.busy;
                        result.max_retries = result.max_retries.max(maps.max_retries);
                    }
                }
                assert!(reference[0][0] > reference[1][0]);
                for (&(case, mode), s) in cases.iter().zip(stats) {
                    let n = s.total.len();
                    assert_eq!(n, ROUNDS * BLOCK);
                    assert_eq!(s.dispatch.len(), if queued { n } else { 0 });
                    assert_eq!(s.packing.len(), if copying { n } else { 0 });
                    let mut record = json!({
                        "case":case,"width":w,"height":h,"queued":queued,"verified":n,"native":!copying,
                        "first_ok":n as u64 - s.retried,"busy":s.busy,"max_retries":s.max_retries,
                        "rearmed":s.rearmed,"immediate":s.busy-s.rearmed,
                        "to_ready_us":distribution(s.to_ready),"ready_to_queue_us":distribution(s.dispatch),
                        "ready_to_input_us":distribution(s.ready_to_input),"total_us":distribution(s.total)
                    });
                    if copying {
                        let pitch = s.packing[0].pitch;
                        let merged = matches!(mode, Packing::C2 | Packing::C4) && pitch == w as usize;
                        let chunks = if merged { 1 } else { (h + h / 2) as usize };
                        let converts = matches!(mode, Packing::C1 | Packing::C2);
                        for sample in &s.packing {
                            assert_eq!((sample.pitch, sample.chunks), (pitch, chunks));
                            assert_eq!(sample.convert_ns.is_some(), converts);
                        }
                        record["pitch"] = json!(pitch);
                        record["chunks"] = json!(chunks);
                        record["alloc_ns"] = distribution(s.packing.iter().map(|t| t.alloc_ns).collect());
                        record["rows_ns"] = distribution(s.packing.iter().map(|t| t.rows_ns).collect());
                        record["vec_to_arc_ns"] = distribution(s.packing.iter().filter_map(|t| t.convert_ns).collect());
                        record["pack_ns"] = distribution(s.packing.iter()
                            .map(|t| t.alloc_ns + t.rows_ns + t.convert_ns.unwrap_or(0)).collect());
                    }
                    println!("{label} {record}");
                }
            });
        }
    }
}

#[test]
#[ignore = "Windows queued NV12 download, native H.264 and MP4 rotation, C4 versus direct"]
fn mf_nv12_recording_comparison() {
    use crate::platform::windows::mf;
    use pipeline::channel::{self, Delivery};
    let _video = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _runtime = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    for size in [SizeInt32 { Width: 1920, Height: 1080 }, UHD] {
        let [w,h] = [size.Width as u32, size.Height as u32];
        std::thread::scope(|scope| {
            let (tx, mut rx) = channel::channel_with_capacity(Default::default(), 1);
            rx.bind();
            // The request selects a comparison mode for the next synthetic
            // texture. No additional transport exists in live capture.
            let (request, requests) = std::sync::mpsc::sync_channel::<bool>(1);
            let (send, jobs) = readback::download_queue(1).unwrap_or_else(|e| panic!("{e}"));
            scope.spawn(move || readback::fixture_download_worker(jobs));
            let capture = scope.spawn(move || {
                let _mta = com_apartment().unwrap_or_else(|e| panic!("{e}"));
                let device = event_api_tests::device();
                let textures = sources(&device, size);
                let format = gpu::VideoFormat::fit([w,h], w, 15).unwrap_or_else(|e| panic!("{e}"));
                let id = MonitorId(1);
                let dispatcher = pipeline::Dispatcher::start([id].into_iter()).unwrap();
                let route = dispatcher.pipeline.register(id).unwrap();
                let notify = dispatcher.pipeline.notifier();
                let mut converter = gpu::Converter::new(&device, gpu::Encoding { format, software: true })
                    .unwrap_or_else(|e| panic!("{e}"));
                converter.completion = Some(gpu_completion::Owner::new(notify.clone()));
                converter.downloads = Some((send, notify));
                let mut get = |index: usize, baseline: bool| {
                    converter.fixture_packing = baseline.then_some(Packing::C4);
                    download(&mut converter, &textures[index % 2], size, &route, &mut Results::default())
                };
                // Validate both complete planes before timing. Exercise eviction
                // of a real unlocked native frame without an encoder reference.
                let (pressure, mut drain) = channel::channel_with_capacity(Default::default(), 1);
                for i in 0..2 {
                    let (encode::Input::Memory(bytes), _) = get(i, true) else { panic!("C4 input") };
                    let (encode::Input::Nv12(frame), _) = get(i, false) else { panic!("native input") };
                    frame.verify(&bytes);
                    match pressure.send_counted(frame, Arc::downgrade) {
                        Delivery::Queued => assert_eq!(i, 0),
                        Delivery::Evicted(old) => { assert_eq!(i, 1); assert!(old.upgrade().is_none()); }
                        Delivery::Closed => panic!("closed pressure queue"),
                    }
                }
                drop(drain.try_recv().unwrap());
                for (index, baseline) in requests.into_iter().enumerate() {
                    tx.send(get(index, baseline));
                }
            });
            for case in ["C4", "direct", "M7"] {
                let samples = encode::mf_input::run_native([w,h], case, || {
                    request.send(case == "C4").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        if let Ok(frame) = rx.try_recv() { return frame; }
                        assert!(!rx.is_drained() && Instant::now() < deadline, "M7 capture deadline");
                        rx.wait(Some(deadline));
                    }
                }).unwrap_or_else(|e| panic!("{e}"));
                println!("PERF_MF_M7_TIME {}", json!({"width":w,"case":case,
                    "ready_to_process_input_us":distribution(samples)}));
            }
            drop(request);
            capture.join().unwrap();
        });
    }
}
