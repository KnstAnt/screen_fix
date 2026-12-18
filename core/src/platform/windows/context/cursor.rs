//! Samples Windows cursor state on the context owner. Custom cursor pixels are
//! copied out of native bitmaps, then a bounded PNG owner publishes assets.

use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io,
    mem::size_of,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::null_mut,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use windows_sys::Win32::{
    Graphics::Gdi::{BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC},
    UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSOR_SUPPRESSED, CURSORINFO, GetCursorInfo, GetIconInfo, HCURSOR, ICONINFO,
        IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
        IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT, LoadCursorW,
    },
};

use crate::{package::{ArtifactKind, ArtifactRef, ImageDigest, metadata::{AttemptLayout, ImageFile}},
    protocol::{ClockOrigin, PhysicalPoint, QpcTick}};
use super::super::{clock, pipeline::{channel, Wake}};
use concurrent_queue::PopError;

const POLL: Duration = Duration::from_millis(50);
const MAX_EDGE: usize = 2048;
const QUEUE: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct State {
    handle: usize,
    visible: bool,
    suppressed: bool,
    approved: bool,
}

pub(super) struct Tracker {
    previous: Option<State>,
    retry_on_capacity: bool,
    standards: Vec<(usize, &'static str)>,
    next_poll: Instant,
    sender: channel::Sender<Job>,
    returned: channel::Receiver<Completion>,
    // A withdrawn job still occupies its FIFO slot until the PNG owner replies.
    pending: VecDeque<Option<Observed>>,
    reported_exit: bool,
}

pub(in crate::platform::windows) struct Port {
    sender: channel::Sender<Job>,
    returned: channel::Receiver<Completion>,
}

pub(in crate::platform::windows) struct Writer {
    jobs: channel::Receiver<Job>,
    returning: channel::Sender<Completion>,
    pub inventory: Vec<ImageFile>,
}

impl Writer {
    pub fn connect(png: Arc<Wake>, buffer: Arc<Wake>) -> (Self, Port) {
        let (sender, jobs) = channel::channel_with_capacity(png, QUEUE);
        let (returning, returned) = channel::channel_with_capacity(buffer, QUEUE);
        (Self { jobs, returning, inventory: Vec::new() }, Port { sender, returned })
    }

    pub fn pending(&self) -> bool { !self.jobs.is_empty() }

    pub fn service(&mut self, layout: &AttemptLayout) {
        let Ok(job) = self.jobs.try_recv() else { return };
        let jobs = &self.jobs;
        if jobs.is_closed() || self.returning.is_closed() { return; }
        let resolved = match catch_unwind(AssertUnwindSafe(||
            write_assets(layout, job.image, &|| jobs.is_closed(), &mut self.inventory))) {
            Ok(result) => result.ok(),
            Err(_) => {
                self.returning.close();
                return;
            }
        };
        self.returning.send(Completion { observed: job.observed, resolved, kind: ResultKind::Asset });
    }
}

impl Tracker {
    pub fn start(port: Port) -> Self {
        let Port { sender, returned } = port;
        let standards = [
            (IDC_ARROW, "arrow"), (IDC_IBEAM, "ibeam"), (IDC_WAIT, "wait"), (IDC_CROSS, "crosshair"),
            (IDC_UPARROW, "up_arrow"), (IDC_SIZENWSE, "size_nwse"), (IDC_SIZENESW, "size_nesw"),
            (IDC_SIZEWE, "size_we"), (IDC_SIZENS, "size_ns"), (IDC_SIZEALL, "size_all"),
            (IDC_NO, "no"), (IDC_HAND, "hand"), (IDC_APPSTARTING, "app_starting"), (IDC_HELP, "help"),
        ].into_iter().filter_map(|(id, name)| {
            let cursor = unsafe { LoadCursorW(null_mut(), id) };
            (!cursor.is_null()).then_some((cursor as usize, name))
        }).collect();
        Self {
            previous: None, retry_on_capacity: false, standards, next_poll: Instant::now(), sender, returned,
            pending: VecDeque::with_capacity(QUEUE), reported_exit: false,
        }
    }

    pub fn reset_observation(&mut self, cutoff: QpcTick) {
        for entry in &mut self.pending {
            if entry.is_some_and(|observed| observed.at >= cutoff) { *entry = None; }
        }
        self.previous = None;
        self.retry_on_capacity = false;
        self.next_poll = Instant::now();
    }

    pub fn current_hint(&self) -> Option<Value> {
        let state = self.previous.filter(|state| state.approved)?;
        let shape = self.standards.iter().find(|(handle, _)| *handle == state.handle).map(|(_, name)| *name);
        Some(json!({
            "shape": shape, "custom": state.handle != 0 && shape.is_none(),
            "visible": state.visible, "suppressed": state.suppressed,
        }))
    }

    pub fn sample(&mut self, force: bool, approved: impl FnOnce(PhysicalPoint) -> bool) -> Option<Completion> {
        let now = Instant::now();
        if !force && now < self.next_poll {
            return None;
        }
        self.next_poll = now + POLL;
        let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        if unsafe { GetCursorInfo(&mut info) } == 0 {
            return None;
        }
        let point = PhysicalPoint { x: info.ptScreenPos.x, y: info.ptScreenPos.y };
        let approved = approved(point);
        let state = State {
            handle: if approved { info.hCursor as usize } else { 0 },
            visible: info.flags & CURSOR_SHOWING != 0, suppressed: info.flags & CURSOR_SUPPRESSED != 0, approved,
        };
        self.observe(state, || clock::qpc().ok(), || Pixels::read(info.hCursor))
    }

    fn observe(&mut self, state: State, stamp: impl FnOnce() -> Option<QpcTick>,
        pixels: impl FnOnce() -> Option<Pixels>) -> Option<Completion> {
        // A slot covers queued work, PNG processing and the unread reply.
        let full = self.pending.len() >= QUEUE;
        if self.previous == Some(state) && (!self.retry_on_capacity || full) {
            return None;
        }
        let at = stamp()?;
        self.previous = Some(state);
        self.retry_on_capacity = false;
        let standard = self.standards.iter().find(|(handle, _)| *handle == state.handle).map(|(_, name)| *name);
        let observed = Observed { at, state, standard };
        if !state.approved || standard.is_some() || state.handle == 0 || !state.visible {
            return Some(Completion::state(observed, CustomAsset::NotNeeded));
        }
        if full {
            self.retry_on_capacity = true;
            return Some(Completion::state(observed, CustomAsset::Unavailable("cursor_overload")));
        }
        let Some(image) = pixels() else {
            return Some(Completion::state(observed, CustomAsset::Unavailable("pixels_unavailable")));
        };
        if self.returned.is_closed() || self.sender.send_or_return(Job { observed, image }, |_| ()).is_err() {
            return Some(Completion::state(observed, CustomAsset::Unavailable("pixels_unavailable")));
        }
        self.pending.push_back(Some(observed));
        Some(Completion::state(observed, CustomAsset::Pending))
    }

    pub fn results(&mut self) -> Vec<Completion> {
        let mut results = Vec::new();
        for _ in 0..QUEUE {
            match self.returned.try_recv() {
                Ok(completion) => {
                    // The single PNG owner returns one result per job in FIFO order.
                    // Distinct observations can have the same QPC stamp.
                    if self.pending.pop_front().flatten().is_some() {
                        results.push(completion);
                    }
                }
                Err(PopError::Empty) => break,
                Err(PopError::Closed) => {
                    results.extend(self.pending.drain(..).flatten().map(|observed| Completion { observed, resolved: None, kind: ResultKind::Asset }));
                    break;
                }
            }
        }
        results
    }

    pub async fn close(&mut self, wait: &std::cell::Cell<Duration>) -> Vec<Completion> {
        self.close_until(wait, Instant::now() + Duration::from_millis(100)).await
    }

    async fn close_until(&mut self, wait: &std::cell::Cell<Duration>, before: Instant) -> Vec<Completion> {
        let mut results = self.results();
        while self.pending.iter().any(Option::is_some) && Instant::now() < before {
            super::super::input::service_again(wait, before.saturating_duration_since(Instant::now())).await;
            if Instant::now() < before { results.extend(self.results()); }
        }
        self.sender.close();
        results.extend(self.pending.drain(..).flatten().map(|observed| Completion { observed, resolved: None, kind: ResultKind::Asset }));
        results
    }
}

impl Tracker {
    /// Whether the asset owner stopped after an unexpected exit; reported once.
    pub fn take_owner_lost(&mut self) -> bool {
        self.returned.is_closed() && !std::mem::replace(&mut self.reported_exit, true)
    }

}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.sender.close();
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("fifo", "cursor_jobs={:?} cursor_results={:?}", self.sender.counts(), self.returned.counts());
    }
}

#[derive(Clone, Copy)]
struct Observed {
    at: QpcTick,
    state: State,
    standard: Option<&'static str>,
}

struct Job {
    observed: Observed,
    image: Pixels,
}

#[derive(Clone, Copy)]
enum CustomAsset {
    NotNeeded,
    Pending,
    /// The asset could not be produced, with its reason; distinct from not needed.
    Unavailable(&'static str),
}

enum ResultKind {
    State { asset: CustomAsset },
    Asset,
}

pub(super) struct Completion {
    observed: Observed,
    resolved: Option<Assets>,
    kind: ResultKind,
}

impl Completion {
    fn state(observed: Observed, asset: CustomAsset) -> Self {
        Self { observed, resolved: None, kind: ResultKind::State { asset } }
    }

    pub fn received(&self) -> QpcTick {
        self.observed.at
    }

    pub fn row(self, origin: ClockOrigin) -> Value {
        let observation = self.observed;
        if !observation.state.approved {
            return json!({ "kind": "cursor", "approved": false });
        }
        let at = origin.time(observation.at).ok();
        match self.kind {
            ResultKind::Asset => json!({
                "kind": "cursor_asset", "cursor_observed_t_us": at,
                "available": self.resolved.is_some(), "image": self.resolved.map(|assets| json!({
                    "png": assets.png.relative_uri(),
                    "xor_mask": assets.xor_mask.map(|mask| mask.relative_uri()),
                    "hotspot": assets.hotspot,
                })),
            }),
            ResultKind::State { asset } => json!({
                "kind": "cursor", "approved": true, "shape": observation.standard,
                "visible": observation.state.visible, "suppressed": observation.state.suppressed,
                "cursor_observed_t_us": at, "custom_asset_pending": matches!(asset, CustomAsset::Pending),
                "custom_asset": match asset {
                    CustomAsset::NotNeeded => "not_needed",
                    CustomAsset::Pending => "pending",
                    CustomAsset::Unavailable(_) => "unavailable",
                },
                "custom_asset_reason": match asset { CustomAsset::Unavailable(reason) => Some(reason), _ => None },
            }),
        }
    }
}

struct Assets {
    png: ArtifactRef,
    xor_mask: Option<ArtifactRef>,
    hotspot: (u32, u32),
}

struct Pixels {
    width: u32,
    height: u32,
    hotspot: (u32, u32),
    rgba: Vec<u8>,
    invert: Option<Vec<u8>>,
}

impl Pixels {
    fn read(cursor: HCURSOR) -> Option<Self> {
        let mut icon = ICONINFO::default();
        if unsafe { GetIconInfo(cursor, &mut icon) } == 0 {
            return None;
        }
        let mask = Bitmap(icon.hbmMask);
        let color = Bitmap(icon.hbmColor);
        let dc = DesktopDc::open()?;
        let (width, mask_height) = mask.size()?;
        let monochrome = color.0.is_null();
        let height = if monochrome {
            if mask_height % 2 != 0 { return None; }
            mask_height / 2
        } else {
            let (color_width, color_height) = color.size()?;
            if (color_width, color_height) != (width, mask_height) { return None; }
            color_height
        };
        if width == 0 || height == 0 || width > MAX_EDGE || height > MAX_EDGE
            || icon.xHotspot as usize >= width || icon.yHotspot as usize >= height
        {
            return None;
        }
        let and_xor = mask.bgra(&dc, width, mask_height)?;
        let pixels = width * height;
        let mut rgba = vec![0; pixels * 4];
        let mut invert = None;
        if monochrome {
            for (index, output) in rgba.chunks_exact_mut(4).enumerate() {
                let and = and_xor[index * 4] != 0;
                let xor = and_xor[(pixels + index) * 4] != 0;
                match (and, xor) {
                    (false, false) => output.copy_from_slice(&[0, 0, 0, 255]),
                    (false, true) => output.copy_from_slice(&[255; 4]),
                    (true, false) => {}
                    (true, true) => {
                        let data = invert.get_or_insert_with(|| vec![0u8; pixels * 4]);
                        data[index * 4..index * 4 + 4].copy_from_slice(&[255; 4]);
                    }
                }
            }
        } else {
            let bgra = color.bgra(&dc, width, height)?;
            let has_alpha = bgra.chunks_exact(4).any(|pixel| pixel[3] != 0);
            for (index, (source, target)) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)).enumerate() {
                if has_alpha {
                    let alpha = u32::from(source[3]);
                    if alpha != 0 {
                        let unmultiply = |channel: u8| ((u32::from(channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                        target.copy_from_slice(&[unmultiply(source[2]), unmultiply(source[1]), unmultiply(source[0]), source[3]]);
                    }
                } else if and_xor[index * 4] == 0 {
                    target.copy_from_slice(&[source[2], source[1], source[0], 255]);
                }
            }
        }
        Some(Self {
            width: width as u32, height: height as u32, hotspot: (icon.xHotspot, icon.yHotspot), rgba, invert,
        })
    }
}

struct Bitmap(HBITMAP);

impl Bitmap {
    fn size(&self) -> Option<(usize, usize)> {
        if self.0.is_null() {
            return None;
        }
        let mut bitmap = BITMAP::default();
        let dimensions = unsafe { GetObjectW(self.0, size_of::<BITMAP>() as i32, (&mut bitmap as *mut BITMAP).cast()) };
        if dimensions != size_of::<BITMAP>() as i32 {
            return None;
        }
        Some((usize::try_from(bitmap.bmWidth).ok()?, usize::try_from(bitmap.bmHeight).ok()?))
    }

    fn bgra(&self, dc: &DesktopDc, width: usize, height: usize) -> Option<Vec<u8>> {
        if width > MAX_EDGE || height > MAX_EDGE * 2 {
            return None;
        }
        let mut format = BITMAPINFO { bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: width as i32, biHeight: -(height as i32),
            biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..Default::default()
        }, ..Default::default() };
        let mut pixels = vec![0; width * height * 4];
        let read = unsafe {
            GetDIBits(dc.0, self.0, 0, height as u32, pixels.as_mut_ptr().cast(), &mut format, DIB_RGB_COLORS)
        };
        (read == height as i32).then_some(pixels)
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DeleteObject(self.0) };
        }
    }
}

struct DesktopDc(windows_sys::Win32::Graphics::Gdi::HDC);

impl DesktopDc {
    fn open() -> Option<Self> {
        let dc = unsafe { GetDC(null_mut()) };
        (!dc.is_null()).then_some(Self(dc))
    }
}

impl Drop for DesktopDc {
    fn drop(&mut self) {
        unsafe { ReleaseDC(null_mut(), self.0) };
    }
}

fn write_assets(layout: &AttemptLayout, image: Pixels, cancelled: &impl Fn() -> bool, inventory: &mut Vec<ImageFile>) -> io::Result<Assets> {
    let png = write_asset(layout, image.width, image.height, &image.rgba, cancelled, inventory)?;
    let xor_mask = image.invert.map(|mask| write_asset(layout, image.width, image.height, &mask, cancelled, inventory)).transpose()?;
    Ok(Assets { png, xor_mask, hotspot: image.hotspot })
}

fn write_asset(layout: &AttemptLayout, width: u32, height: u32, rgba: &[u8], cancelled: &impl Fn() -> bool,
    inventory: &mut Vec<ImageFile>,
) -> io::Result<ArtifactRef> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"screen_fix/cursor/rgba8");
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(rgba);
    let kind = ArtifactKind::CursorImage(ImageDigest(*hasher.finalize().as_bytes()));
    let destination = layout.path(kind);
    let artifact = ArtifactRef { attempt: layout.id().clone(), kind };
    let file = artifact.relative_uri();
    let known = inventory.iter().position(|entry| entry.file == file);
    match destination.metadata() {
        Ok(meta) => {
            // Gate 4 resolves both image and mask through this attempt's inventory.
            if let Some(index) = known {
                let entry = &inventory[index];
                if meta.is_file() && entry.bytes != 0 && meta.len() == entry.bytes
                    && (entry.width, entry.height) == (width, height)
                {
                    return Ok(artifact);
                }
            }
            return Err(io::ErrorKind::InvalidData.into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let pending = destination.with_extension("pending");
    // Clean up only a temporary file created by this job.
    let output = OpenOptions::new().write(true).create_new(true).open(&pending)?;
    let encoded = encode(output, width, height, rgba).and_then(|bytes| {
        if cancelled() {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        } else {
            super::super::move_file(&pending, &destination, false).map(|()| bytes)
        }
    });
    if encoded.is_err() {
        let _ = fs::remove_file(pending);
    }
    let entry = ImageFile { file, bytes: encoded?, width, height };
    if let Some(index) = known { inventory[index] = entry; } else { inventory.push(entry); }
    Ok(artifact)
}

/// Write the PNG and return its length.
fn encode(mut file: fs::File, width: u32, height: u32, rgba: &[u8]) -> io::Result<u64> {
    let mut encoder = png::Encoder::new(&mut file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(io::Error::other)?;
    writer.write_image_data(rgba).map_err(io::Error::other)?;
    writer.finish().map_err(io::Error::other)?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

#[test]
fn one_cursor_result_retires_only_one_observation_with_the_same_stamp() {
    let (writer, port) = Writer::connect(Default::default(), Default::default());
    let mut tracker = Tracker::start(port);
    let observed = |handle| Observed {
        at: QpcTick(50), standard: None,
        state: State { handle, approved: true, visible: true, suppressed: false },
    };
    tracker.pending.extend([Some(observed(1)), Some(observed(2))]);
    writer.returning.send(Completion { observed: observed(1), resolved: None, kind: ResultKind::Asset });
    let first = tracker.results();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].observed.state.handle, 1);
    assert_eq!(tracker.pending.len(), 1);
    drop(writer);
    assert!(tracker.take_owner_lost());
    assert!(!tracker.take_owner_lost());
    let remaining = tracker.results();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].observed.state.handle, 2);
    assert!(remaining[0].resolved.is_none());
    assert!(tracker.results().is_empty());
}

#[test]
fn pause_retires_late_assets_without_consuming_a_resumed_observation() {
    let (writer, port) = Writer::connect(Default::default(), Default::default());
    let mut tracker = Tracker::start(port);
    let observed = |at| Observed {
        at: QpcTick(at), standard: None,
        state: State { handle: 1, approved: true, visible: true, suppressed: false },
    };
    tracker.pending.extend([Some(observed(9)), Some(observed(10)), Some(observed(11))]);
    tracker.reset_observation(QpcTick(10));
    assert_eq!(tracker.pending.len(), 3);
    tracker.pending.push_back(Some(observed(20)));
    for at in [9, 10, 11, 20] {
        writer.returning.send(Completion { observed: observed(at), resolved: None, kind: ResultKind::Asset });
    }
    let times: Vec<_> = tracker.results().iter().map(Completion::received).collect();
    assert_eq!(times, [QpcTick(9), QpcTick(20)]);
    assert!(tracker.pending.is_empty());
}

#[test]
fn cursor_assets_reuse_only_inventoried_files_and_keep_mask_failures_local() {
    let root = std::env::temp_dir().join(format!("screen-fix-cursor-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir_all(root.join(crate::package::RAW_CURSORS)).unwrap();
    let layout = AttemptLayout::still_fixture(root.clone());
    let flag = std::cell::Cell::new(false);
    let cancelled = || flag.get();
    let mut inventory = Vec::new();
    let image = || Pixels {
        width: 2, height: 1, hotspot: (1, 0), rgba: vec![0, 0, 0, 255, 0, 0, 0, 0],
        invert: Some(vec![0, 0, 0, 0, 255, 255, 255, 255]),
    };
    let first = write_assets(&layout, image(), &cancelled, &mut inventory).unwrap();
    assert_eq!(first.hotspot, (1, 0));
    let mask = first.xor_mask.unwrap().relative_uri();
    assert_ne!(first.png.relative_uri(), mask);
    let saved = inventory.clone();
    assert_eq!(saved.len(), 2);
    assert!(write_assets(&layout, image(), &cancelled, &mut inventory).is_ok());
    assert_eq!(inventory, saved);
    inventory.retain(|entry| entry.file != mask);
    assert!(write_assets(&layout, image(), &cancelled, &mut inventory).is_err());
    assert_eq!(inventory.len(), 1);
    fs::remove_file(root.join(&mask)).unwrap();
    let pending = root.join(&mask).with_extension("pending");
    fs::write(&pending, b"existing").unwrap();
    assert!(write_assets(&layout, image(), &cancelled, &mut inventory).is_err());
    assert_eq!(fs::read(&pending).unwrap(), b"existing");
    fs::remove_file(&pending).unwrap();
    flag.set(true);
    assert!(write_assets(&layout, image(), &cancelled, &mut inventory).is_err());
    assert!(!pending.exists() && !root.join(&mask).exists());
    assert_eq!(inventory.len(), 1);
    flag.set(false);
    assert!(write_assets(&layout, image(), &cancelled, &mut inventory).is_ok());
    assert_eq!(inventory, saved);
    fs::remove_file(root.join(&mask)).unwrap();
    assert!(write_assets(&layout, image(), &cancelled, &mut inventory).is_ok());
    assert_eq!(inventory, saved);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
mod r17_cursor {
    use super::*;
    use std::cell::Cell;

    fn start() -> (Writer, Tracker) {
        let (writer, port) = Writer::connect(Default::default(), Default::default());
        let mut tracker = Tracker::start(port);
        tracker.standards = vec![(1, "arrow")];
        (writer, tracker)
    }

    fn state(handle: usize) -> State {
        State { handle, approved: true, visible: true, suppressed: false }
    }

    fn pixels() -> Option<Pixels> {
        Some(Pixels { width: 1, height: 1, hotspot: (0, 0), rgba: vec![255; 4], invert: None })
    }

    fn submit(t: &mut Tracker, id: usize, at: i64) {
        let row = t.observe(state(id), || Some(QpcTick(at)), pixels).expect("missing observation");
        assert_eq!(row.received(), QpcTick(at));
        assert!(matches!(row.kind, ResultKind::State { asset: CustomAsset::Pending }));
    }

    fn full() -> (Writer, Tracker) {
        let (w, mut t) = start();
        assert_eq!(QUEUE, 4);
        for id in 2..=5 { submit(&mut t, id, id as i64); }
        (w, t)
    }

    // Hold a real job outside the FIFO to model PNG work without thread timing.
    fn reply(w: &Writer, job: Job) {
        w.returning.send(Completion { observed: job.observed, resolved: None, kind: ResultKind::Asset });
    }

    fn drain(w: &mut Writer, t: &mut Tracker) -> Vec<usize> {
        let mut ids = Vec::new();
        while let Ok(job) = w.jobs.try_recv() {
            reply(w, job);
            ids.extend(t.results().iter().map(|row| row.observed.state.handle));
        }
        assert!(t.pending.is_empty());
        ids
    }

    #[test]
    fn standard_cursor_skips_pixels_and_full_fifo_preserves_admitted_jobs() {
        let (mut w, mut t) = start();
        let standard = t.observe(state(1), || Some(QpcTick(1)), || panic!()).unwrap();
        assert_eq!(standard.observed.standard, Some("arrow"));
        assert!(matches!(standard.kind, ResultKind::State { asset: CustomAsset::NotNeeded }));
        assert!(t.observe(state(2), || None, || panic!()).is_none());
        for id in 2..=5 { submit(&mut t, id, id as i64); }
        let reads = Cell::new(0);
        let row = t.observe(state(6), || Some(QpcTick(10)), || {
            reads.set(reads.get() + 1);
            pixels()
        }).unwrap();
        assert_eq!(row.received(), QpcTick(10));
        assert_eq!(t.pending.len(), QUEUE);
        let ids = drain(&mut w, &mut t);
        eprintln!("PERF_LAST phase=cursor_full reads={} returned={ids:?}", reads.get());
        assert_eq!(ids, [2, 3, 4, 5]);
        assert_eq!(reads.get(), 0);
        assert!(matches!(row.kind, ResultKind::State { asset: CustomAsset::Unavailable(_) }));
    }

    #[test]
    fn active_png_preserves_every_admitted_reply() {
        let (mut w, mut t) = full();
        let active = w.jobs.try_recv().unwrap();
        let fifth = t.observe(state(6), || Some(QpcTick(6)), pixels).unwrap();
        let admitted = matches!(fifth.kind, ResultKind::State { asset: CustomAsset::Pending });
        reply(&w, active);
        let mut ids: Vec<_> = t.results().iter().map(|r| r.observed.state.handle).collect();
        ids.extend(drain(&mut w, &mut t));
        eprintln!("PERF_LAST phase=cursor_active fifth_pending={admitted} returned={ids:?}");
        let mut expected = vec![2, 3, 4, 5];
        if admitted { expected.push(6); }
        assert_eq!(ids, expected, "an admitted observation lost its reply");
        assert!(!admitted, "active PNG counts towards the limit");
    }

    #[test]
    fn unread_results_still_occupy_slots() {
        let (mut w, mut t) = full();
        while let Ok(job) = w.jobs.try_recv() { reply(&w, job); }
        let row = t.observe(state(6), || Some(QpcTick(6)), pixels).unwrap();
        let queued = w.pending();
        let ids: Vec<_> = t.results().iter().map(|r| r.observed.state.handle).collect();
        eprintln!("PERF_LAST phase=cursor_unread queued={queued} returned={ids:?}");
        assert_eq!(ids, [2, 3, 4, 5]);
        assert!(!queued, "unread replies still count");
        assert!(matches!(row.kind, ResultKind::State { asset: CustomAsset::Unavailable(_) }));
        submit(&mut t, 6, 7);
        assert_eq!(drain(&mut w, &mut t), [6]);
    }

    #[test]
    fn retry_once_on_fresh_sample_after_consumption() {
        let (mut w, mut t) = full();
        let _ = t.observe(state(6), || Some(QpcTick(6)), pixels).unwrap();
        for at in 7..10 {
            assert!(t.observe(state(6), || Some(QpcTick(at)), || panic!("duplicate read")).is_none());
        }
        assert!(t.current_hint().is_some());
        let job = w.jobs.try_recv().unwrap();
        reply(&w, job);
        assert_eq!(t.results().len(), 1);
        let retry = t.observe(state(6), || Some(QpcTick(10)), pixels);
        eprintln!("PERF_LAST phase=cursor_retry retried={}", retry.is_some());
        let row = retry.expect("same visible shape must retry");
        assert!(matches!(row.kind, ResultKind::State { asset: CustomAsset::Pending }));
        assert_eq!(row.received(), QpcTick(10));
        assert!(t.observe(state(6), || Some(QpcTick(11)), || panic!()).is_none());
        for id in [3, 4, 5, 6] {
            let job = w.jobs.try_recv().unwrap();
            assert_eq!(job.observed.state.handle, id);
            reply(&w, job);
            let rows = t.results();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].received(), QpcTick(if id == 6 { 10 } else { id as i64 }));
        }
        assert!(!w.pending() && t.pending.is_empty());
    }

    #[test]
    fn retry_respects_current_visibility_approval_and_shape() {
        for next in [State { visible: false, ..state(6) }, State { approved: false, ..state(0) },
            state(1), state(7)] {
            let (mut w, mut t) = full();
            let _ = t.observe(state(6), || Some(QpcTick(6)), pixels).unwrap();
            let job = w.jobs.try_recv().unwrap();
            reply(&w, job);
            assert_eq!(t.results().len(), 1);
            let row = t.observe(next, || Some(QpcTick(7)), || {
                assert_eq!(next.handle, 7);
                pixels()
            }).unwrap();
            assert!(row.observed.state == next);
            assert!(t.observe(next, || Some(QpcTick(8)), || panic!()).is_none());
            let mut expected = vec![3, 4, 5];
            if next.handle == 7 {
                assert!(matches!(row.kind, ResultKind::State { asset: CustomAsset::Pending }));
                expected.push(7);
            } else {
                assert!(matches!(row.kind, ResultKind::State { asset: CustomAsset::NotNeeded }));
            }
            assert_eq!(drain(&mut w, &mut t), expected);
        }
    }

    #[test]
    fn pause_preserves_active_tombstone_and_equal_stamp_order() {
        let (mut w, mut t) = start();
        submit(&mut t, 2, 10);
        let active = w.jobs.try_recv().unwrap();
        t.reset_observation(QpcTick(10));
        for id in 3..=5 { submit(&mut t, id, 20); }
        let _ = t.observe(state(6), || Some(QpcTick(21)), pixels).unwrap();
        reply(&w, active);
        let withdrawn = t.results();
        let ids = drain(&mut w, &mut t);
        eprintln!("PERF_LAST phase=cursor_pause withdrawn_returned={} resumed={ids:?}", withdrawn.len());
        assert!(withdrawn.is_empty(), "withdrawn reply escaped after resume");
        assert_eq!(ids, [3, 4, 5]);
    }

    #[test]
    fn stop_expires_only_admitted_live_jobs_at_capacity() {
        use std::{future::Future, pin::pin, task::{Context, Poll, Waker}};
        let (mut w, mut t) = full();
        let first = w.jobs.try_recv().unwrap();
        reply(&w, first);
        let active = w.jobs.try_recv().unwrap();
        t.reset_observation(QpcTick(5));
        let _ = t.observe(state(6), || Some(QpcTick(6)), pixels).unwrap();
        let wait = Cell::new(Duration::ZERO);
        let mut cx = Context::from_waker(Waker::noop());
        let polled = {
            let mut close = pin!(t.close_until(&wait, Instant::now()));
            close.as_mut().poll(&mut cx)
        };
        let Poll::Ready(rows) = polled else { panic!("expired Stop suspended"); };
        let ids: Vec<_> = rows.iter().map(|r| r.observed.state.handle).collect();
        eprintln!("PERF_LAST phase=cursor_stop returned={ids:?}");
        assert_eq!(ids, [2, 3, 4]);
        assert!(rows.iter().all(|r| r.resolved.is_none()));
        assert!(w.jobs.is_closed() && t.pending.is_empty());
        reply(&w, active);
        assert!(t.results().is_empty());
    }
}

#[test]
fn stop_keeps_ready_cursor_and_expires_only_unfinished_work() {
    use std::{cell::Cell, future::Future, pin::pin, task::{Context, Poll, Waker}};
    let (writer, port) = Writer::connect(Default::default(), Default::default());
    let mut tracker = Tracker::start(port);
    let observed = |at| Observed {
        at: QpcTick(at), standard: None,
        state: State { handle: 1, approved: true, visible: true, suppressed: false },
    };
    tracker.pending.extend([Some(observed(1)), Some(observed(2))]);
    let layout = AttemptLayout::still_fixture(std::env::temp_dir());
    let png = ArtifactRef { attempt: layout.id().clone(), kind: ArtifactKind::CursorImage(ImageDigest([1; 32])) };
    writer.returning.send(Completion {
        observed: observed(1), resolved: Some(Assets { png, xor_mask: None, hotspot: (0, 0) }), kind: ResultKind::Asset,
    });
    let wait = Cell::new(Duration::ZERO);
    let mut cx = Context::from_waker(Waker::noop());
    let polled = {
        let mut close = pin!(tracker.close_until(&wait, Instant::now()));
        close.as_mut().poll(&mut cx)
    };
    let Poll::Ready(rows) = polled else {
        panic!("expired cursor work must not suspend the buffer");
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].received(), QpcTick(1));
    assert!(rows[0].resolved.is_some());
    assert_eq!(rows[1].received(), QpcTick(2));
    assert!(rows[1].resolved.is_none());
    assert!(writer.jobs.is_closed());
    assert!(!tracker.take_owner_lost());
    writer.returning.send(Completion { observed: observed(2), resolved: None, kind: ResultKind::Asset });
    assert!(tracker.results().is_empty());
}
