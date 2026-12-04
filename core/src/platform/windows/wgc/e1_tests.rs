//! Manual immediate-copy -> cross-thread Close -> owned destination readback probe.
use super::*;
use std::sync::mpsc::{self, SyncSender};
use windows::Win32::{Foundation::HWND, System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use super::super::event_api_tests::{device, ProbeGuard};
use super::super::{native::NativeImages, readback::Budget};
use crate::capture::frame::FrameExtent;
use windows::Win32::Graphics::{Direct3D11::{D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ},
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM};

// Test consumer only: after source Close, read the independently owned destination.
// This is not a new wait in production and is never used to authorize source return.
fn digest(images: &NativeImages, texture: &ID3D11Texture2D, extent: FrameExtent) -> blake3::Hash {
    let context = images.context();
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.CopyResource(&images.still_staging, texture);
        context.Map(&images.still_staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
    }
    let mut hash = blake3::Hasher::new();
    for row in 0..extent.height.get() as usize {
        let bytes = unsafe { std::slice::from_raw_parts(
            mapped.pData.cast::<u8>().add(row * mapped.RowPitch as usize), extent.width.get() as usize * 4) };
        hash.update(bytes);
    }
    unsafe { context.Unmap(&images.still_staging, 0); }
    hash.finalize()
}

type Expected = (i64, QpcTick, Arc<ID3D11Texture2D>);
type Receipt = (usize, i64, QpcTick, Duration);
fn verify_return(
    generation: usize, returned: &mpsc::Receiver<Receipt>,
    expected: &mut std::collections::VecDeque<Expected>, images: &NativeImages,
    extent: FrameExtent, retained: &mut Option<(Arc<ID3D11Texture2D>, blake3::Hash)>,
) {
    let (epoch, source, receipt, close_time) = returned.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(epoch, generation);
    let (expected_source, expected_receipt, destination) = expected.pop_front().unwrap();
    assert_eq!((source, receipt), (expected_source, expected_receipt));
    // Keep an old owned image while further WGC frames rotate through the pool.
    if let Some((old, before)) = retained.take() {
        assert_eq!(digest(images, &old, extent), before, "owned image changed after WGC pool reuse");
    }
    let after_close = digest(images, &destination, extent);
    println!("E1 generation={epoch} source_100ns={source} close_us={} pixels={after_close}", close_time.as_micros());
    *retained = Some((destination, after_close));
}

struct TestWindow {
    hwnd: usize,
    thread: Option<thread::JoinHandle<()>>,
    changed: mpsc::Receiver<()>,
}
impl TestWindow {
    fn new() -> Self {
        let (ready, receive) = mpsc::sync_channel(1);
        let (changed, changes) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let title: Vec<u16> = "screen_fix E1 test window\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(0, class.as_ptr(), title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE, 40, 40, 320, 240,
                std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            assert!(!hwnd.is_null(), "CreateWindowExW failed");
            ready.send(hwnd as usize).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_APP + 1 {
                    let text: Vec<u16> = format!("E1 generated image {}\0", msg.wParam).encode_utf16().collect();
                    SetWindowTextW(hwnd, text.as_ptr());
                    if msg.lParam != 0 {
                        SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 420, 300, SWP_NOMOVE | SWP_NOZORDER);
                    }
                    // Controlled client pixels, independent of title/DWM animations.
                    use windows_sys::Win32::Graphics::Gdi::*;
                    UpdateWindow(hwnd);
                    let dc = GetDC(hwnd);
                    let mut client = windows_sys::Win32::Foundation::RECT::default();
                    GetClientRect(hwnd, &mut client);
                    let brush = CreateSolidBrush(test_color(msg.wParam));
                    FillRect(dc, &client, brush);
                    GdiFlush();
                    DeleteObject(brush);
                    ReleaseDC(hwnd, dc);
                    changed.send(()).unwrap();
                } else if msg.message == WM_APP + 2 {
                    DestroyWindow(hwnd);
                    break;
                } else {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        });
        Self { hwnd: receive.recv_timeout(Duration::from_secs(5)).unwrap(), thread: Some(thread), changed: changes }
    }
    fn change(&self, sequence: usize, resize: bool) {
        assert_ne!(unsafe { PostMessageW(self.hwnd as _, WM_APP + 1, sequence, resize as isize) }, 0);
        self.changed.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
impl Drop for TestWindow {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.hwnd as _, WM_APP + 2, 0, 0); }
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

#[test]
#[ignore = "manual E1 WGC transfer/return/resize probe; requires interactive desktop"]
fn e1_wgc_transfer_return_resize() {
    let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let window = TestWindow::new();
    let device = device();
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().unwrap();
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(window.hwnd as _)).unwrap() };
    let mut capture = NativeCapture::start(item.clone(), &device, item.Size().unwrap(),
        DirectXPixelFormat::B8G8R8A8UIntNormalized, false, intake::Signals::new(super::super::pipeline::Notify::default())).unwrap_or_else(|e| panic!("{e}"));
    let (wake, ready) = mpsc::sync_channel(1);
    let token = capture.pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
        let _ = wake.try_send(());
        Ok(())
    })).unwrap();
    type Job = (usize, ProbeFrame, i64, QpcTick);
    let (send, receive): (SyncSender<Job>, _) = mpsc::sync_channel(3);
    let (done, returned) = mpsc::sync_channel(3);
    let closer = thread::spawn(move || {
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        while let Ok((generation, frame, source, receipt)) = receive.recv() {
            assert_eq!(frame.received, receipt);
            assert_eq!(frame.source_100ns().unwrap_or_else(|e| panic!("{e}")), source);
            let begin = Instant::now();
            frame.close().unwrap_or_else(|e| panic!("{e}"));
            done.send((generation, source, receipt, begin.elapsed())).unwrap();
        }
    });
    // A failed probe must not unwind a live pool against its return worker.
    let mut guard = ProbeGuard(true);
    let mut total = 0;
    let mut max_outstanding = 0;
    for generation in 0..2 {
        // Like capture admission, restart the timestamp high-water mark at a new geometry.
        let mut last_source = None;
        let size = capture.size;
        let extent = FrameExtent::new(size.Width as u32, size.Height as u32).unwrap();
        let images = NativeImages::new(&device, extent, &Arc::new(Budget::default()))
            .unwrap_or_else(|e| panic!("{e}"));
        let mut retained = None;
        let mut outstanding = 0;
        let mut expected = std::collections::VecDeque::new();
        for number in 0..8 {
            window.change(generation * 8 + number, false);
            let deadline = Instant::now() + Duration::from_secs(5);
            let frame = loop {
                // Empty drain then event wait: callback coalescing cannot lose readiness.
                assert!(Instant::now() < deadline, "no advancing WGC frame before the original deadline");
                match capture.pool.TryGetNextFrame() {
                    Ok(frame) => {
                        let source = frame.SystemRelativeTime().unwrap().Duration;
                        if last_source.is_some_and(|old| source <= old) {
                            eprintln!("E1 raw timestamp rejected: generation={generation} previous={last_source:?} current={source}");
                            frame.Close().unwrap();
                            continue;
                        }
                        break frame;
                    },
                    Err(error) if error.code().is_ok() => {}, // successful null result
                    Err(error) => panic!("TryGetNextFrame: {error}"),
                }
                ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            };
            assert_eq!(frame.ContentSize().unwrap(), size, "actual frame extent after recreation");
            let source = frame.SystemRelativeTime().unwrap().Duration;
            assert!(last_source.is_none_or(|old| source > old), "accepted source timestamps must increase within a geometry");
            last_source = Some(source);
            let receipt = clock::qpc().unwrap_or_else(|e| panic!("{e}"));
            let frame = ProbeFrame { frame: Some(frame), received: receipt };
            // Reuse the production copy+Flush and scoped source access. NO fence,
            // query or Map before handing the lease to its return worker.
            let destination = frame.with_texture(size, DXGI_FORMAT_B8G8R8A8_UNORM,
                |source| images.copy(source, None)).unwrap_or_else(|e| panic!("{e}"))
                .expect("unexpected frame extent").expect("four-slot native pool exhausted");
            expected.push_back((source, receipt, destination));
            send.send((generation, frame, source, receipt)).unwrap_or_else(|_| panic!("return worker disconnected"));
            outstanding += 1;
            max_outstanding = max_outstanding.max(outstanding);
            if outstanding == 3 {
                verify_return(generation, &returned, &mut expected, &images, extent, &mut retained);
                outstanding -= 1;
                total += 1;
            }
        }
        while outstanding > 0 {
            verify_return(generation, &returned, &mut expected, &images, extent, &mut retained);
            outstanding -= 1;
            total += 1;
        }
        assert!(expected.is_empty());
        if let Some((last, before)) = retained.take() {
            assert_eq!(digest(&images, &last, extent), before);
        }
        drop(images); // no simultaneous old/new native pools during resize
        if generation == 0 {
            window.change(100, true);
            let deadline = Instant::now() + Duration::from_secs(5);
            let changed_size = loop {
                assert!(Instant::now() < deadline, "no changed ContentSize after actual resize");
                match capture.pool.TryGetNextFrame() {
                    Ok(frame) => {
                        let actual = frame.ContentSize().unwrap();
                        frame.Close().unwrap(); // probe-only, no production ownership here
                        if actual != size { break actual; }
                        continue; // drain old-size frames; wait only after actual empty
                    }
                    Err(error) if error.code().is_ok() => {},
                    Err(error) => panic!("resize frame: {error}"),
                }
                ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            };
            assert!(changed_size.Width > size.Width && changed_size.Height > size.Height);
            capture.reconfigure(changed_size, false, true).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(capture.size, changed_size);
        }
    }
    drop(send);
    closer.join().unwrap();
    capture.pool.RemoveFrameArrived(token).unwrap();
    capture.close().unwrap_or_else(|e| panic!("{e}"));
    guard.0 = false;
    assert_eq!(total, 16);
    assert!(max_outstanding <= 3);
    println!("E1 returned={total} generations=2 max_outstanding={max_outstanding}; immediate copy, no source completion wait, destination stable after return");
}

// Manual E1 baseline intentionally controls the return thread itself. Production
// uses the reserved return shell; both paths reuse the same scoped texture access.
struct ProbeFrame { frame: Option<Direct3D11CaptureFrame>, received: QpcTick }
impl ProbeFrame {
    fn source_100ns(&self) -> Result<i64, ProbeError> {
        Ok(stage(self.frame.as_ref().unwrap().SystemRelativeTime(), "E1 source time")?.Duration)
    }
    fn with_texture<T>(&self, size: SizeInt32, format: DXGI_FORMAT,
        copy: impl FnOnce(&ID3D11Texture2D) -> Result<T, ProbeError>) -> Result<Option<T>, ProbeError>
    { super::with_texture(self.frame.as_ref().unwrap(), size, format, copy) }
    fn close(mut self) -> Result<(), ProbeError> {
        stage(self.frame.take().unwrap().Close(), "E1 return")
    }
}
impl Drop for ProbeFrame {
    fn drop(&mut self) { if let Some(frame) = self.frame.take() { let _ = frame.Close(); } }
}

fn test_color(sequence: usize) -> u32 {
    let red = 32 + (sequence as u32 * 11) % 192;
    let green = 32 + (sequence as u32 * 17) % 192;
    let blue = 32 + (sequence as u32 * 23) % 192;
    red | (green << 8) | (blue << 16)
}
fn center_color(images: &NativeImages, texture: &ID3D11Texture2D, extent: FrameExtent,
    completion: Option<(&std::rc::Rc<super::super::gpu_completion::Owner>, &super::super::pipeline::Owner, &ID3D11Device)>,
) -> u32 {
    let context = images.context();
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let prepared = completion.map(|(owner, _, device)| owner.prepare(device, super::super::gpu_completion::Kind::Still)
        .unwrap_or_else(|e| panic!("{e}")).unwrap());
    let mut guard = ProbeGuard(prepared.is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    unsafe { context.CopyResource(&images.still_staging, texture); }
    if let Some(prepared) = prepared {
        let ticket = prepared.submit(context).unwrap_or_else(|e| panic!("{e}"));
        let (owner, route, _) = completion.unwrap();
        loop {
            assert!(Instant::now() < deadline, "WGC destination notification missed its deadline");
            route.service();
            owner.service().unwrap_or_else(|e| panic!("{e}"));
            if ticket.ready() { break; }
            route.wait(Some(deadline));
        }
        assert!(!owner.has_pending());
    }
    guard.0 = false;
    let flags = if completion.is_some() { windows::Win32::Graphics::Direct3D11::D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32 } else { 0 };
    let mut map_retries = 0;
    loop {
        if completion.is_some() {
            assert!(Instant::now() < deadline, "WGC destination readback timed out after {map_retries} retries");
        }
        let result = unsafe { context.Map(&images.still_staging, 0, D3D11_MAP_READ, flags, Some(&mut mapped)) };
        if completion.is_some() && result.as_ref().err().is_some_and(|error|
            error.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING) {
            let (owner, route, device) = completion.unwrap();
            map_retries += 1;
            let prepared = owner.prepare(device, super::super::gpu_completion::Kind::Still)
                .unwrap_or_else(|e| panic!("{e}")).expect("the retired still slot is reusable");
            guard.0 = true;
            let ticket = prepared.submit(context).unwrap_or_else(|e| panic!("{e}"));
            while !ticket.ready() {
                assert!(Instant::now() < deadline, "WGC destination retry notification timed out");
                route.service();
                owner.service().unwrap_or_else(|e| panic!("{e}"));
                if !ticket.ready() { route.wait(Some(deadline)); }
            }
            guard.0 = false;
            assert!(!owner.has_pending());
            continue;
        }
        result.unwrap();
        break;
    }
    if completion.is_some() { println!("E5 WGC readback: map_retries={map_retries}"); }
    let pixel = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>()
        .add((extent.height.get() / 2) as usize * mapped.RowPitch as usize + (extent.width.get() / 2) as usize * 4), 4) };
    let color = u32::from(pixel[2]) | (u32::from(pixel[1]) << 8) | (u32::from(pixel[0]) << 16);
    unsafe { context.Unmap(&images.still_staging, 0); }
    if completion.is_some() { assert!(Instant::now() < deadline, "WGC destination pixels exceeded the original deadline"); }
    color
}

#[test]
#[ignore = "manual E3 production WGC intake/return/resize; requires interactive desktop"]
fn e3_wgc_production_handoff_pixels_and_resize() { production_handoff(false); }

#[test]
#[ignore = "manual E5 WGC intake/return -> destination GPU notification; real resize and pixels"]
fn e5_wgc_gpu_events_pixels_and_resize() { production_handoff(true); }

fn production_handoff(events: bool) {
    let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let window = TestWindow::new();
    let device = device();
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().unwrap();
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(window.hwnd as _)).unwrap() };
    let initial = item.Size().unwrap();
    let id = crate::protocol::MonitorId(1);
    let dispatcher = super::super::pipeline::Dispatcher::start([id].into_iter()).unwrap();
    let owner = dispatcher.pipeline.register(id).unwrap();
    let completion = super::super::gpu_completion::Owner::new(dispatcher.pipeline.notifier());
    let (mut capture, _, _) = start_monitor(item, &device, initial, false, true, false,
        id, 0, dispatcher.pipeline.notifier(), None).unwrap_or_else(|e| panic!("{e}"));
    let mut total = 0;
    for generation in 0..2 {
        // Like capture admission, restart the timestamp high-water mark at a new geometry.
        let mut last_source = None;
        let size = capture.size;
        let extent = FrameExtent::new(size.Width as u32, size.Height as u32).unwrap();
        let images = NativeImages::new(&device, extent, &Arc::new(Budget::default())).unwrap_or_else(|e| panic!("{e}"));
        for number in 0..8 {
            let sequence = generation * 8 + number;
            window.change(sequence, false);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                owner.service();
                assert!(Instant::now() < deadline, "expected generated pixels were not captured");
                let Some(frame) = capture.newest().unwrap_or_else(|e| panic!("{e}")) else {
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now())); continue;
                };
                let source = frame.source_100ns().unwrap_or_else(|e| panic!("{e}"));
                // This probe calls raw WGC intake, bypassing CaptureOwner::admit_frame.
                // Match its NonMonotonic rejection rather than demanding raw delivery order.
                if last_source.is_some_and(|old| source <= old) {
                    eprintln!("E3/E5 raw timestamp rejected: generation={generation} image={sequence} previous={last_source:?} current={source}");
                    frame.return_ready();
                    continue;
                }
                assert!(last_source.is_none_or(|old| source > old));
                last_source = Some(source);
                assert_eq!(frame.content_size(), size);
                let received = frame.received();
                let destination = frame.with_texture(size, DXGI_FORMAT_B8G8R8A8_UNORM,
                    |source| images.copy(source, None)).unwrap_or_else(|e| panic!("{e}")).unwrap().unwrap();
                frame.return_ready(); // no source fence; real production return owner
                if center_color(&images, &destination, extent, events.then_some((&completion, &owner, &device))) == test_color(sequence) {
                    println!("E3 generation={generation} image={sequence} source_100ns={source} receipt_qpc={} expected_color={:#x}", received.0, test_color(sequence));
                    total += 1; break;
                }
            }
        }
        drop(images);
        if generation == 0 {
            window.change(100, true);
            let deadline = Instant::now() + Duration::from_secs(5);
            let changed = loop {
                owner.service();
                assert!(Instant::now() < deadline, "no changed ContentSize after actual resize");
                if let Some(frame) = capture.newest().unwrap_or_else(|e| panic!("{e}")) {
                    let size = frame.content_size(); frame.return_ready();
                    if size != initial { break size; }
                } else { thread::park_timeout(deadline.saturating_duration_since(Instant::now())); }
            };
            assert!(changed.Width > initial.Width && changed.Height > initial.Height);
            capture.reconfigure(changed, false, true).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(capture.size, changed);
        }
    }
    capture.close().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(total, 16);
    println!("E3/E5 production handoff: events={events}; 16 controlled images, two actual sizes, source/receipt preserved, shutdown drained");
}

#[test]
#[ignore = "manual E5 source return after production destination Signal/registration failure"]
fn e5_wgc_source_return_after_destination_failure() {
    use super::super::gpu_completion::{Owner, Kind, InjectFailure};
    let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    for failure in [InjectFailure::Signal, InjectFailure::Registration] {
        let window = TestWindow::new();
        let device = device();
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().unwrap();
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(window.hwnd as _)).unwrap() };
        let size = item.Size().unwrap();
        let id = crate::protocol::MonitorId(1);
        let dispatcher = super::super::pipeline::Dispatcher::start([id].into_iter()).unwrap();
        let route = dispatcher.pipeline.register(id).unwrap();
        let completion = Owner::new(dispatcher.pipeline.notifier());
        let (capture, _, _) = start_monitor(item, &device, size, false, true, false,
            id, 0, dispatcher.pipeline.notifier(), None).unwrap_or_else(|e| panic!("{e}"));
        let extent = FrameExtent::new(size.Width as u32, size.Height as u32).unwrap();
        let images = NativeImages::new(&device, extent, &Arc::new(Budget::default())).unwrap_or_else(|e| panic!("{e}"));
        window.change(1, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let frame = loop {
            assert!(Instant::now() < deadline, "source frame timeout");
            route.service();
            if let Some(frame) = capture.newest().unwrap_or_else(|e| panic!("{e}")) { break frame; }
            route.wait(Some(deadline));
        };
        let prepared = completion.prepare(&device, Kind::Still).unwrap_or_else(|e| panic!("{e}")).unwrap();
        let destination = frame.with_texture(size, DXGI_FORMAT_B8G8R8A8_UNORM,
            |source| images.copy(source, None)).unwrap_or_else(|e| panic!("{e}")).unwrap().unwrap();
        assert!(prepared.inject_failure(failure).submit(images.context()).is_err());
        assert!(!completion.has_pending());
        // Same unwind path as an executor error: lease Drop enqueues terminal
        // cleanup on the existing return owner after all source aliases ended.
        drop(frame);
        capture.close().unwrap_or_else(|e| panic!("{e}"));
        drop(destination);
        assert!(Instant::now() < deadline, "source return was stranded by destination failure");
    }
}

#[test]
#[ignore = "manual E5 real pending source lease cancellation at pause/stop/format/epoch boundaries"]
fn e5_wgc_pending_source_lifecycle() {
    let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    for change in 0..4 {
        let window = TestWindow::new();
        let device = device();
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().unwrap();
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(window.hwnd as _)).unwrap() };
        let size = item.Size().unwrap();
        let id = crate::protocol::MonitorId(1);
        let dispatcher = super::super::pipeline::Dispatcher::start([id].into_iter()).unwrap();
        let route = dispatcher.pipeline.register(id).unwrap();
        let (capture, _, _) = start_monitor(item, &device, size, false, true, false,
            id, 0, dispatcher.pipeline.notifier(), None).unwrap_or_else(|e| panic!("{e}"));
        window.change(1, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let frame = loop {
            assert!(Instant::now() < deadline, "pending source fixture timeout");
            route.service();
            if let Some(frame) = capture.newest().unwrap_or_else(|e| panic!("{e}")) { break frame; }
            route.wait(Some(deadline));
        };
        super::super::monitor::integration_tests::cancel_source_approval(frame, change);
        capture.close().unwrap_or_else(|e| panic!("{e}"));
        assert!(Instant::now() < deadline, "pending source survived its lifecycle boundary");
    }
}
