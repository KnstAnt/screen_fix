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
    let mut capture = Capture::start(item.clone(), &device, item.Size().unwrap(),
        DirectXPixelFormat::B8G8R8A8UIntNormalized, false).unwrap_or_else(|e| panic!("{e}"));
    let (wake, ready) = mpsc::sync_channel(1);
    let token = capture.pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
        let _ = wake.try_send(());
        Ok(())
    })).unwrap();
    type Job = (usize, BorrowedFrame, i64, QpcTick);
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
                match capture.pool.TryGetNextFrame() {
                    Ok(frame) => break frame,
                    Err(error) if error.code().is_ok() => {}, // successful null result
                    Err(error) => panic!("TryGetNextFrame: {error}"),
                }
                ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            };
            let source = frame.SystemRelativeTime().unwrap().Duration;
            let receipt = clock::qpc().unwrap_or_else(|e| panic!("{e}"));
            let frame = BorrowedFrame { frame: Some(frame), received: receipt };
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
            capture.reconfigure(item.Size().unwrap(), false, true).unwrap_or_else(|e| panic!("{e}"));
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
