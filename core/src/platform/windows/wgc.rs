use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use windows::{
    Foundation::{Metadata::ApiInformation, TypedEventHandler},
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
            GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
    Win32::{
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_TEXTURE2D_DESC},
            Dxgi::{DXGI_ERROR_UNSUPPORTED, IDXGIDevice, Common::DXGI_FORMAT},
        },
        Foundation::{E_INVALIDARG, E_NOTIMPL},
        System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
    },
    core::{HSTRING, IInspectable, Interface},
};

use crate::{capture::frame::CaptureColor, protocol::QpcTick};

use super::{ProbeError, ProbeKind, clock, stage, unavailable};

const POOL_BUFFERS: i32 = 3;
/// `AsyncStatus::Started` and `AsyncStatus::Completed` of the access request.
/// The status type lives in a crate this package does not depend on.
const ASYNC_STARTED: i32 = 0;
const ASYNC_COMPLETED: i32 = 1;
/// The startup wait for the borderless capture access decision.
const BORDERLESS_ACCESS_WAIT: Duration = Duration::from_secs(2);
const BORDERLESS_ACCESS_POLL: Duration = Duration::from_millis(10);

/// Start capture in the monitor's color mode. HDR is tone-mapped from FP16
/// only with a known SDR white level; otherwise, or when FP16 is rejected,
/// it uses the system BGRA8 conversion (VID-8).
mod returns;
mod intake;
pub(super) use intake::{Capture, BorrowedFrame};
type FaultHandler = Arc<dyn Fn(&ProbeError) + Send + Sync>;

pub(super) fn start_monitor(
    item: GraphicsCaptureItem, device: &ID3D11Device, size: SizeInt32,
    hdr: bool, white_known: bool, borderless: bool,
    monitor: crate::protocol::MonitorId, generation: u64, notify: super::pipeline::Notify,
    worker: Option<&super::controller::WorkerSession>,
) -> Result<(Capture, CaptureColor, Option<i32>), ProbeError> {
    let fault: Option<FaultHandler> = worker.map(|worker| {
        let worker = worker.clone();
        Arc::new(move |error: &ProbeError| {
            use crate::{package::diagnostics::FailureComponent, session::fault::FaultReport};
            worker.report_fault(FaultReport::attempt(&error.to_error(FailureComponent::Capture)));
            worker.request_stop();
        }) as FaultHandler
    });
    Capture::start(item, device.clone(), size, hdr, white_known, borderless, monitor, generation, notify, fault)
}

/// The VID-8 color rule: FP16 for an HDR monitor with a known SDR white
/// level, else BGRA8. A rejected FP16 format falls back to BGRA8 and
/// returns the rejection code with the result and its color.
fn with_color_fallback<T>(
    hdr: bool, white_known: bool, mut attempt: impl FnMut(DirectXPixelFormat) -> Result<T, ProbeError>,
) -> Result<(T, CaptureColor, Option<i32>), ProbeError> {
    let mut fallback = None;
    if hdr && white_known {
        match attempt(DirectXPixelFormat::R16G16B16A16Float) {
            Ok(value) => return Ok((value, CaptureColor::HdrToneMappedToSdr, None)),
            Err(error) => {
                if let Some(code) = format_rejection(&error) {
                    fallback = Some(code);
                } else {
                    return Err(error);
                }
            }
        }
    }
    let value = attempt(DirectXPixelFormat::B8G8R8A8UIntNormalized)?;
    let color = if hdr { CaptureColor::HdrSystemBgra8 } else { CaptureColor::Sdr };
    Ok((value, color, fallback))
}

/// A pool or session setup call, whose rejection may be format evidence.
fn setup<T>(result: windows::core::Result<T>, name: &'static str) -> Result<T, ProbeError> {
    stage(result, name).map_err(|error| error.with_kind(ProbeKind::CaptureSetup))
}

fn format_rejection(error: &ProbeError) -> Option<i32> {
    let code = error.source.as_ref()?.code();
    // Never treat device removal, callback and permission failures as format evidence.
    (error.kind() == ProbeKind::CaptureSetup
        && matches!(code, E_INVALIDARG | E_NOTIMPL | DXGI_ERROR_UNSUPPORTED)).then_some(code.0)
}

struct NativeCapture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: Option<GraphicsCaptureSession>,
    device: IDirect3DDevice,
    arrival_token: Option<i64>,
    closed_token: Option<i64>,
    pub size: SizeInt32,
    pub border_visible: bool,
    pool_closed: bool,
}

impl NativeCapture {
    fn start(
        item: GraphicsCaptureItem, device: &ID3D11Device, size: SizeInt32,
        format: DirectXPixelFormat, borderless_allowed: bool,
        signals: Arc<intake::Signals>,
    ) -> Result<Self, ProbeError> {
        let dxgi: IDXGIDevice = stage(device.cast(), "Get the DXGI device")?;
        let winrt = stage(unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }, "Create the WinRT capture device")?;
        let device: IDirect3DDevice = stage(winrt.cast(), "Get the WinRT D3D11 interface")?;
        let pool = setup(Direct3D11CaptureFramePool::CreateFreeThreaded(&device, format, POOL_BUFFERS, size),
            "Create the free-threaded WGC frame pool")?;
        let mut capture = Self {
            item, pool, session: None, device, arrival_token: None, closed_token: None,
            size, border_visible: true, pool_closed: false,
        };
        let arrival = signals.clone();
        capture.arrival_token = Some(stage(capture.pool.FrameArrived(
            &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                arrival.arrival();
                Ok(())
            })
        ), "Subscribe to WGC frame availability")?);

        let closed = signals;
        capture.closed_token = Some(stage(capture.item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed.close();
                Ok(())
            })
        ), "Subscribe to WGC item closure")?);
        let session = setup(capture.pool.CreateCaptureSession(&capture.item), "Create the WGC session")?;
        capture.session = Some(session);
        let session = capture.session.as_ref().ok_or_else(|| unavailable("The WGC session is unavailable"))?;
        stage(session.SetIsCursorCaptureEnabled(false), "Disable WGC cursor capture")?;
        if borderless_allowed && session.SetIsBorderRequired(false).is_ok() {
            capture.border_visible = false;
        }
        setup(session.StartCapture(), "Start WGC capture")?;
        Ok(capture)
    }

    pub fn reconfigure(&mut self, size: SizeInt32, hdr: bool, white_known: bool) -> Result<(CaptureColor, Option<i32>), ProbeError> {
        let ((), color, fallback) = with_color_fallback(hdr, white_known, |format| self.recreate(size, format))?;
        Ok((color, fallback))
    }

    fn recreate(&mut self, size: SizeInt32, format: DirectXPixelFormat) -> Result<(), ProbeError> {
        // Intake drains every lease before entering this generation barrier.
        setup(self.pool.Recreate(&self.device, format, POOL_BUFFERS, size), "Recreate the WGC frame pool")?;
        self.size = size;
        Ok(())
    }

    pub fn close(mut self) -> Result<(), ProbeError> {
        self.close_resources()
    }

    fn close_resources(&mut self) -> Result<(), ProbeError> {
        let arrival = self.arrival_token.take().map_or(Ok(()), |token| {
            stage(self.pool.RemoveFrameArrived(token), "Unsubscribe from WGC frame availability")
        });
        let closed = self.closed_token.take().map_or(Ok(()), |token| {
            stage(self.item.RemoveClosed(token), "Unsubscribe from WGC item closure")
        });
        let session = self.session.take().map_or(Ok(()), |session| {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("wgc_close", "phase=callback_removal_finished arrival_ok={} closed_ok={}", arrival.is_ok(), closed.is_ok());
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("wgc_session_close");
            stage(session.Close(), "Close the WGC session")
        });
        let pool = if self.pool_closed {
            Ok(())
        } else {
            self.pool_closed = true;
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("wgc_close", "phase=before_pool_close session_ok={}", session.is_ok());
            #[cfg(feature = "dev-log")]
            let _cpu = super::gpu_diagnostics::Cpu::new("wgc_pool_close");
            stage(self.pool.Close(), "Close the WGC frame pool")
        };
        arrival.and(closed).and(session).and(pool)
    }
}

impl Drop for NativeCapture {
    fn drop(&mut self) {
        let _ = self.close_resources();
    }
}

fn with_texture<T>(
    frame: &Direct3D11CaptureFrame, size: SizeInt32, format: DXGI_FORMAT,
    copy: impl FnOnce(&ID3D11Texture2D) -> Result<T, ProbeError>,
) -> Result<Option<T>, ProbeError> {
        #[cfg(feature = "dev-log")]
        let access_timer = super::gpu_diagnostics::Cpu::new("wgc_texture_access");
        let surface = stage(frame.Surface(), "Get the WGC frame surface")?;
        let access: IDirect3DDxgiInterfaceAccess = stage(surface.cast(), "Get DXGI access to the WGC surface")?;
        let texture: ID3D11Texture2D = stage(unsafe { access.GetInterface() }, "Get the WGC texture")?;
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut description) };
        if size.Width <= 0 || size.Height <= 0
            || size.Width as u32 > description.Width || size.Height as u32 > description.Height
        {
            return Err(unavailable("The WGC frame bounds exceed the texture dimensions"));
        }
        if description.Format != format {
            return Err(unavailable("The WGC surface pixel format differs from the configured pool format"));
        }
        #[cfg(feature = "dev-log")]
        drop(access_timer);
        copy(&texture).map(Some)
}

pub(super) fn request_borderless() -> bool {
    let session = HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession");
    let property = HSTRING::from("IsBorderRequired");
    if !ApiInformation::IsPropertyPresent(&session, &property).unwrap_or(false) {
        return false;
    }
    let Ok(request) = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) else {
        return false;
    };
    // The user or OS may never grant access. Bound the startup wait on this worker.
    let deadline = Instant::now() + BORDERLESS_ACCESS_WAIT;
    loop {
        match request.Status() {
            Ok(status) if status.0 == ASYNC_STARTED && Instant::now() < deadline => thread::sleep(BORDERLESS_ACCESS_POLL),
            Ok(status) if status.0 == ASYNC_COMPLETED => return request.GetResults().is_ok_and(|status| status == AppCapabilityAccessStatus::Allowed),
            _ => {
                let _ = request.Cancel();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod e1_tests;
