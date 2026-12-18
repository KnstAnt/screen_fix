//! M4/M5 use the same tracked samples and output checks as M1–M3.
use super::*;
use crate::platform::windows::{event_api_tests, gpu_completion, pipeline, readback};
use pipeline::channel::{self, Delivery};
use windows::Win32::Graphics::{Direct3D11::{D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT}, Dxgi::Common::DXGI_FORMAT_NV12};

fn capture(size: [u32; 2], expected: &[u8], tx: channel::Sender<Arc<nv12::Frame>>,
    stopped: channel::Sender<Arc<nv12::Frame>>) -> Result<(usize, usize, Weak<nv12::Frame>), ProbeError> {
    let _mta = com_apartment()?;
    let device = event_api_tests::device();
    let context = unsafe { device.GetImmediateContext() }.unwrap();
    let [w, h] = size;
    let length = u32::try_from(expected.len()).unwrap();
    assert_eq!(length, w * (h + h / 2));
    let target = pixels::texture(&device, w, h, DXGI_FORMAT_NV12, 0, true)?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { target.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.CPUAccessFlags = 0;
    let initial = D3D11_SUBRESOURCE_DATA { pSysMem: expected.as_ptr().cast(),
        SysMemPitch: w, SysMemSlicePitch: length };
    let mut texture = None;
    stage(unsafe { device.CreateTexture2D(&desc, Some(&initial), Some(&mut texture)) },
        "Create the M4 NV12 source")?;
    let texture = texture.unwrap();
    let id = crate::protocol::MonitorId(1);
    let dispatcher = pipeline::Dispatcher::start([id].into_iter()).unwrap();
    let route = dispatcher.pipeline.register(id).unwrap();
    let events = gpu_completion::Owner::new(dispatcher.pipeline.notifier());
    let mut final_watch = Weak::new();
    let mut pitch = 0;
    let mut chunks = 0;
    // Cancel a live copy, then force an eviction and finally deliver a frame.
    for pass in 0..3 {
        let mut copy = true;
        let deadline = Instant::now() + PROGRESS_TIMEOUT;
        let (mapped, rows) = loop {
            let ready = events.prepare(&device, gpu_completion::Kind::Conversion)?.unwrap();
            if copy {
                unsafe { context.CopyResource(&target, &texture) };
                copy = false;
            }
            let ticket = ready.submit(&context)?;
            let mut guard = event_api_tests::ProbeGuard(true);
            while !ticket.ready() {
                assert!(Instant::now() < deadline, "M4 completion deadline");
                route.service();
                events.service()?;
                if !ticket.ready() { route.wait(Some(deadline)); }
            }
            guard.0 = false;
            if let Some(pair) = pixels::map_after_completion(ticket.ready(), || pixels::map_rows(
                &context, &target, w as usize, (h + h / 2) as usize,
                ["video_map", "video_rows", "video_unmap"]))? { break pair; }
            assert!(Instant::now() < deadline, "M4 staging remained busy");
        };
        pitch = rows.fixture_pitch();
        if pass == 0 {
            readback::check_cancelled_copy(mapped, rows, expected.len());
            continue;
        }
        let ready_at = Instant::now();
        let (send, mut jobs) = readback::download_queue(1)?;
        let mut pending = readback::download_video(&send, &dispatcher.pipeline.notifier(), mapped, rows, None)?;
        let job = jobs.try_recv().expect("M4 queued download");
        thread::scope(|scope| scope.spawn(move || job.copy()).join().unwrap());
        let Some(Ok(readback::Copied::Native(written))) = pending.poll()? else { panic!("M4 copy reply") };
        assert_eq!(written.bytes, expected.len());
        chunks = written.chunks;
        // The successful reply retired this destination's sole writer.
        let item = unsafe { pending.finish(written, ready_at)? };
        drop(pending);
        let watch = Arc::downgrade(&item);
        if pass == 1 {
            assert!(matches!(stopped.send_counted(item.clone(), |_| ()), Delivery::Closed));
            assert_eq!(Arc::strong_count(&item), 1);
        }
        let status = tx.send_counted(item, Arc::downgrade);
        match (pass, status) {
            (1, Delivery::Queued) => assert!(watch.upgrade().is_some()),
            (2, Delivery::Evicted(old)) => {
                assert!(old.upgrade().is_none());
                final_watch = watch;
            }
            _ => panic!("M4 FIFO did not drop exactly the oldest frame"),
        }
    }
    Ok((pitch, chunks, final_watch))
}

pub(super) fn handoff(size: [u32; 2], source: &[u8], forced: bool, wrapped: bool) -> Arc<nv12::Frame> {
    let (tx, mut rx) = channel::channel_with_capacity(Default::default(), 1);
    let (closed, stop) = channel::channel_with_capacity(Default::default(), 1);
    drop(stop);
    // Keep the receiver live in the video MTA until capture has exited.
    let (pitch, chunks, final_watch) = thread::scope(|scope| {
        scope.spawn(move || capture(size, source, tx, closed).unwrap_or_else(|e| panic!("{e}")))
            .join().unwrap()
    });
    let frame = rx.try_recv().unwrap();
    assert!(rx.is_drained());
    assert!(Weak::ptr_eq(&final_watch, &Arc::downgrade(&frame)));
    let rows = (size[1] + size[1] / 2) as usize;
    assert_eq!(chunks, if pitch == size[0] as usize { 1 } else { rows });
    frame.verify(source);
    let (pending, drain) = channel::channel_with_capacity(Default::default(), 1);
    pending.send(frame.clone());
    assert_eq!(Arc::strong_count(&frame), 2);
    drop(drain);
    assert_eq!(Arc::strong_count(&frame), 1);
    println!("PERF_MF_HANDOFF {}", json!({"width":size[0],"height":size[1],"pitch":pitch,"forced":forced,"wrapped":wrapped,
        "chunks":chunks,"verified":source.len(),"cancelled":1,"evicted":1,"closed":1,"drained":1}));
    frame
}

pub(super) fn pattern(size: [u32; 2]) -> Arc<[u8]> {
    let y = (size[0] * size[1]) as usize;
    let mut bytes = vec![0u8; y + y / 2];
    for (i, v) in bytes[..y].iter_mut().enumerate() { *v = 16 + (i % 199) as u8; }
    for uv in bytes[y..].chunks_exact_mut(2) { uv.copy_from_slice(&[80, 172]); }
    bytes.into()
}

#[test]
#[ignore = "Windows D3D11 NV12 to MF across capture, CPU and video with repeated H.264 inputs"]
fn mf_nv12_handoff_and_reuse() {
    let _mta = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _runtime = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    let mut failures = 0;
    for size in [[1920u32,1080u32], [3840,2160]] {
        let source = pattern(size);
        // A separate M4 delivery per case gives each stream exclusive
        // ownership of its persistent reference, even on a failed run.
        for wrapped in [false, true] {
            for forced in [true, false] {
                let buffer = handoff(size, &source, forced, wrapped);
                let shared = SharedInput { buffer, source: source.clone(), forced, wrapped,
                    last: None, submitted: 0, fallbacks: 0, reused: 0 };
                if let Err(error) = run_with(size, 0, true, Some(shared)) {
                    failures += 1;
                    eprintln!("M5 width={} forced={forced} wrapped={wrapped} failed: {error}", size[0]);
                }
            }
        }
    }
    assert_eq!(failures, 0, "M5 failed cases");
}
