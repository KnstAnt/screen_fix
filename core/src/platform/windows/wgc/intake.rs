//! The capture thread dequeues, copies and closes each WGC frame.
use super::*;
use std::sync::atomic::AtomicU64;
use crate::protocol::MonitorId;
use super::super::pipeline;

pub(super) struct Signals {
    pub(super) closed: Arc<AtomicBool>,
    revision: AtomicU64,
    notify: pipeline::Notify,
}
impl Signals {
    pub fn new(notify: pipeline::Notify) -> Arc<Self> {
        Arc::new(Self { closed: Arc::new(AtomicBool::new(false)), revision: AtomicU64::new(1), notify })
    }
    pub fn arrival(&self) {
        self.revision.fetch_add(1, Ordering::Release);
        self.notify.publish(pipeline::Event::Wgc);
    }
}
/// Rc keeps the originating pool alive until Close and final interface release.
pub(in crate::platform::windows) struct BorrowedFrame {
    frame: Option<Direct3D11CaptureFrame>,
    owner: std::rc::Rc<returns::Owner>,
    received: QpcTick,
    source: i64,
    size: SizeInt32,
    #[cfg(feature = "dev-log")] monitor: MonitorId,
    #[cfg(feature = "dev-log")] generation: u64,
}
impl BorrowedFrame {
    #[cfg(test)]
    pub fn content_size(&self) -> SizeInt32 { self.size }
    pub fn received(&self) -> QpcTick { self.received }
    pub fn source_100ns(&self) -> i64 { self.source }
    pub fn with_texture<T>(&self, expected: SizeInt32, format: DXGI_FORMAT,
        copy: impl FnOnce(&ID3D11Texture2D) -> Result<T, ProbeError>,
    ) -> Result<Option<T>, ProbeError> {
        if self.size != expected { return Ok(None); }
        super::with_texture(self.frame.as_ref().expect("borrowed WGC frame"), expected, format, copy)
    }
    pub fn return_ready(mut self) -> Result<(), ProbeError> { self.close_frame() }

    fn close_frame(&mut self) -> Result<(), ProbeError> {
        let Some(frame) = self.frame.take() else { return Ok(()) };
        #[cfg(feature = "dev-log")]
        let start = Instant::now();
        let result = stage(frame.Close(), "Return the borrowed frame to WGC");
        #[cfg(feature = "dev-log")]
        let closed = Instant::now();
        drop(frame);
        #[cfg(feature = "dev-log")]
        self.owner.record_return(self.monitor, self.generation, closed.duration_since(start), closed.elapsed(), result.is_err());
        result
    }
}
impl Drop for BorrowedFrame {
    fn drop(&mut self) {
        if let Err(error) = self.close_frame() { self.owner.record(error); }
    }
}

type Configured = (CaptureColor, Option<i32>);

pub(in crate::platform::windows) struct Capture {
    owner: std::rc::Rc<returns::Owner>,
    signals: Arc<Signals>,
    generation: u64,
    empty_revision: Option<u64>,
    #[cfg(feature = "dev-log")] monitor: MonitorId,
    pub size: SizeInt32,
    pub border_visible: bool,
}
impl Capture {
    pub fn start(item: GraphicsCaptureItem, device: ID3D11Device, size: SizeInt32,
        hdr: bool, white_known: bool, borderless: bool, _monitor: MonitorId, generation: u64,
        notify: pipeline::Notify, fault_handler: Option<FaultHandler>,
    ) -> Result<(Self, CaptureColor, Option<i32>), ProbeError> {
        let signals = Signals::new(notify);
        let (native, color, fallback) = with_color_fallback(hdr, white_known, |format|
            NativeCapture::start(item.clone(), &device, size, format, borderless, signals.clone()))?;
        let border_visible = native.border_visible;
        Ok((Self { owner: std::rc::Rc::new(returns::Owner::new(native, fault_handler)), signals, generation,
            empty_revision: None, #[cfg(feature = "dev-log")] monitor: _monitor, size, border_visible }, color, fallback))
    }

    pub fn frames_returned(&self) -> bool { std::rc::Rc::strong_count(&self.owner) == 1 }

    pub fn item_closed(&self) -> bool { self.signals.closed.load(Ordering::Acquire) }

    pub fn newest(&mut self) -> Result<Option<BorrowedFrame>, ProbeError> {
        self.owner.check()?;
        let native = &self.owner.native;
        if self.empty_revision == Some(self.signals.revision.load(Ordering::Acquire)) { return Ok(None); }
        let mut newest = None;
        for _ in 0..POOL_BUFFERS {
            if std::rc::Rc::strong_count(&self.owner) > POOL_BUFFERS as usize { break; }
            let before = self.signals.revision.load(Ordering::Acquire);
            let frame = match native.pool.TryGetNextFrame() {
                Ok(frame) => frame,
                Err(error) if error.code().is_ok() => { self.empty_revision = Some(before); break; }
                Err(error) => return stage(Err(error), "Get the next WGC frame"),
            };
            let mut borrowed = BorrowedFrame { frame: Some(frame), owner: self.owner.clone(), received: QpcTick(0),
                source: 0, size: SizeInt32::default(),
                #[cfg(feature = "dev-log")] monitor: self.monitor,
                #[cfg(feature = "dev-log")] generation: self.generation,
            };
            borrowed.received = clock::qpc()?;
            let frame = borrowed.frame.as_ref().expect("new WGC frame");
            borrowed.source = stage(frame.SystemRelativeTime(), "Read the WGC source timestamp")?.Duration;
            borrowed.size = stage(frame.ContentSize(), "Read the WGC frame bounds")?;
            drop(newest.replace(borrowed));
            self.owner.check()?;
        }
        Ok(newest)
    }

    pub fn reconfigure(&mut self, size: SizeInt32, hdr: bool, white_known: bool) -> Result<Configured, ProbeError> {
        self.owner.check()?;
        let generation = self.generation.checked_add(1).ok_or_else(|| unavailable("The WGC generation overflowed"))?;
        let owner = std::rc::Rc::get_mut(&mut self.owner).ok_or_else(|| unavailable("A WGC frame still owns the previous pool"))?;
        let result = owner.native.reconfigure(size, hdr, white_known)?;
        self.generation = generation;
        self.empty_revision = None;
        self.size = size;
        Ok(result)
    }

    pub fn close(self) -> Result<(), ProbeError> {
        self.owner.check()?;
        let owner = std::rc::Rc::try_unwrap(self.owner).map_err(|_| unavailable("A WGC frame is still borrowed at capture close"))?;
        owner.native.close()
    }
}
