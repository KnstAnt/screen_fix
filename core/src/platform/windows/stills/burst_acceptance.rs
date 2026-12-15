//! Integration fixtures at the admitted-frame / approved-event boundary.
//! Real D3D pool/readback, temporal selection, shared admission and PNG files.
//! They do not simulate OS input privacy classification or the journal merger.
use super::*;
use std::{collections::{BTreeMap, BTreeSet}, fs, io::{BufReader, Write}, path::PathBuf, sync::Arc, thread};
use windows::Win32::{Foundation::HMODULE, Graphics::{
    Direct3D::D3D_DRIVER_TYPE_HARDWARE,
    Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, ID3D11Device, ID3D11Texture2D},
    Dxgi::{IDXGIAdapter, Common::DXGI_FORMAT_B8G8R8A8_UNORM},
}};
use crate::{capture::frame::FrameExtent, package::metadata::{AttemptLayout, PngCounters},
    protocol::{EventRef, StreamId, StreamSequence}};
use super::super::super::{com_apartment, pixels, controller::WorkerSession, still_time::Interval,
    pipeline::channel, readback_selection::Message, native::{FrameHistory, NativeFrame, RECORDS}};
use super::super::slot::{DropLog, Public, Trigger};

struct Expected { source: i64, receipt: i64, event_time: i64, event: bool, rgba: Vec<u8> }

struct Fixture {
    route: Option<super::super::super::pipeline::Owner>,
    root: PathBuf,
    device: ID3D11Device,
    source: ID3D11Texture2D,
    images: NativeImages,
    readbacks: readback::Readbacks,
    stills: Stills,
    png: still_png::Inbox,
    worker: still_png::Worker,
    layout: AttemptLayout,
    session: WorkerSession,
    counters: PngCounters,
    expected: BTreeMap<u64, Expected>,
    history: FrameHistory,
    incoming: channel::Receiver<Message>,
    origin: Instant,
    extent: FrameExtent,
    stress: bool,
    budget: std::rc::Rc<readback::Budget>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        Self::sized(name, 64, 48, false)
    }

    fn sized(name: &str, width: u32, height: u32, stress: bool) -> Self {
        let root = std::env::temp_dir().join(format!("screen-fix-{name}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join("raw/images")).unwrap();
        let mut device: Option<ID3D11Device> = None;
        unsafe {
            D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None).unwrap();
        }
        let device = device.unwrap();
        let extent = FrameExtent::new(width, height).unwrap();
        let budget = std::rc::Rc::new(readback::Budget::default());
        let images = NativeImages::new(&device, extent, &budget).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(images.allocation_bytes(), 4 * u64::from(width) * u64::from(height) * 4);
        let source = pixels::texture(&device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false)
            .unwrap_or_else(|e| panic!("{e}"));
        let mut readbacks = readback::Readbacks::new(budget.clone());
        let (output, incoming) = super::super::super::readback_selection::inputs(Default::default());
        readbacks.output = Some(output);
        let (png, mut rows, worker) = still_png::Worker::new(1);
        let (_, stills) = Stills::new(rows.remove(0), Default::default());
        let layout = AttemptLayout::still_fixture(root.clone());
        let session = WorkerSession::still_fixture(root.clone());
        Self { route: None, root, device, source, images, readbacks, stills, png, worker, layout, session,
            counters: Default::default(), expected: BTreeMap::new(), history: FrameHistory::default(), incoming: incoming.frames, origin: Instant::now(), extent, stress, budget }
    }

    fn wait_until(&self, deadline: Instant) {
        if let Some(route) = &self.route { route.wait(Some(deadline)); }
        else { thread::sleep(Duration::from_millis(1)); }
    }

    fn service(&mut self, write: bool) {
        if let Some(route) = &self.route { route.service(); }
        self.readbacks.poll(&self.images, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
        self.readbacks.queue_oldest(&self.device, &mut self.images).unwrap_or_else(|e| panic!("{e}"));
        while let Ok(Message::Still(stamp, result, _)) = self.incoming.try_recv() {
            self.stills.receive_copy(stamp.id, result);
        }
        self.stills.attach_shared_work(&self.readbacks.bans);
        self.stills.refresh_confirmation();
        for work in self.stills.copies.values_mut() { work.advance(); }
        self.stills.submit_png(&self.png);
        if write {
            self.worker.fixture_step(&self.layout, &self.session, &mut self.counters);
        } else if !self.stress {
            // Both full-size fixtures run the PNG owner on another thread.
            self.worker.receive_jobs();
        }
        if let Some(frame) = self.history.records.back() { self.stills.sample_occupancy(frame.metadata.id.epoch); }
        assert!(self.images.cpu.used() <= 20);
    }

    fn generate(&mut self, id: u64, event: bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.images.free_destinations() == 0 {
            assert!(Instant::now() < deadline, "native pool failed to progress");
            self.service(false);
            self.wait_until(deadline);
        }
        // Independent expected bytes: each image includes its ID and pixel position.
        let (width, height) = (self.extent.width.get(), self.extent.height.get());
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        let mut rgba = Vec::with_capacity(64 * 48 * 4);
        for pixel in 0..width * height {
            let [b, g, r, a] = if self.stress {
                let mut v = pixel.wrapping_add((id as u32).wrapping_mul(0x9e3779b9));
                v = (v ^ (v >> 16)).wrapping_mul(0x7feb352d);
                v = (v ^ (v >> 15)).wrapping_mul(0x846ca68b);
                let [b, g, r, _] = (v ^ (v >> 16)).to_le_bytes();
                [b, g, r, 255]
            } else { [id as u8, pixel as u8, (pixel / 64) as u8, 255] };
            bgra.extend_from_slice(&[b, g, r, a]);
            if !self.stress { rgba.extend_from_slice(&[r, g, b, a]); }
        }
        let source_time = 100_000 + i64::try_from(self.origin.elapsed().as_micros()).unwrap();
        unsafe { self.images.context().UpdateSubresource(&self.source, 0, None, bgra.as_ptr().cast(), width * 4, 0); }
        let texture = self.images.copy(&self.source, None).unwrap_or_else(|e| panic!("{e}")).expect("prepared destination");
        let mut metadata = readback::fixture_pixels(id).metadata;
        metadata.extent = self.extent;
        metadata.geometry.bounds = crate::protocol::PhysicalRect::new(0, 0, width as i32, height as i32).unwrap();
        metadata.source_t_us = SessionTimeUs(source_time);
        metadata.recv_t_us = SessionTimeUs(source_time + 13);
        let interval = Interval { geometry: metadata.geometry.id, capture: metadata.id.epoch,
            admission: metadata.admission, elevated: false };
        let event_time = source_time - 7;
        self.expected.insert(id, Expected { source: source_time, receipt: source_time + 13, event_time, event, rgba });
        let metadata = Arc::new(metadata);
        self.images.remember(texture, metadata.clone());
        if self.history.records.len() == RECORDS {
            let removed = self.history.records.pop_front().unwrap();
            self.stills.retire(removed.metadata.id);
            self.history.last_evicted = Some(Arc::unwrap_or_clone(removed.metadata));
        }
        self.history.records.push_back(NativeFrame::record(metadata.clone()));
        self.stills.remember(metadata.clone());
        if event {
            // Synthetic approved event: use the real next selector, not direct job insertion.
            let selected = self.stills.select_next(&self.history, interval, SessionTimeUs(event_time));
            let Selected::Retained(frame) = &selected else { panic!("eligible event frame not selected"); };
            assert_eq!(*frame, metadata.id);
            let mut slot = Public::new(Trigger::Next, Role::Image, SessionTimeUs(event_time),
                metadata.geometry.id, metadata.admission, State::Selected(selected));
            slot.event = Some(EventRef { stream: StreamId::Input, seq: StreamSequence(id + 1) });
            slot.interval = Some(interval);
            self.stills.public.push_back(slot);
        }
        self.service(false);
    }

    fn produce(&mut self, count: u64, spacing: Duration, events: impl Fn(u64) -> bool) {
        let start = Instant::now();
        for id in 0..count {
            let due = start + spacing * u32::try_from(id).unwrap();
            while Instant::now() < due {
                self.service(false);
                thread::sleep(Duration::from_millis(1));
            }
            self.generate(id, events(id));
        }
        assert!(start.elapsed() < Duration::from_secs(1), "generation exceeded one second; throughput fixture failed");
        // No PNG encoding or publication has run: saving cannot hide insufficient burst capacity.
        assert_eq!(fs::read_dir(self.root.join("raw/images")).unwrap().count(), 0);
    }

    fn drain_and_verify(&mut self) {
        let wanted: BTreeSet<_> = self.expected.iter().filter_map(|(&id, e)| e.event.then_some(id)).collect();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            self.service(true);
            if self.stills.public.iter().all(|slot| matches!(&slot.state,
                State::Work(frame) if self.stills.copies[frame].outcome().is_some())) { break; }
            assert!(Instant::now() < deadline, "PNG drain timed out: {}", self.root.display());
            thread::sleep(Duration::from_millis(1));
        }
        // Persist actual production row serialization; read it back independently.
        // This checks the serializer boundary, not the separate ordered journal merger.
        let path = self.root.join("raw/fixture-stills.jsonl");
        let mut journal = fs::File::create(&path).unwrap();
        for slot in &self.stills.public {
            let State::Work(frame) = &slot.state else { panic!("unfinished slot"); };
            let (outcome, withdrawn) = self.stills.copies[frame].outcome().unwrap();
            assert!(!withdrawn);
            assert!(matches!(outcome, SlotOutcome::Saved { deduplicated: false, .. }));
            let row = slot.row(&outcome, &mut DropLog::default()).value().unwrap();
            writeln!(journal, "{}", serde_json::to_string(&row).unwrap()).unwrap();
        }
        journal.sync_all().unwrap();
        drop(journal);
        let mut seen = BTreeSet::new();
        let mut files = BTreeSet::new();
        for line in fs::read_to_string(path).unwrap().lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            let id = row["frame_obs_id"].as_u64().unwrap();
            assert!(seen.insert(id), "duplicate image row");
            let expected = &self.expected[&id];
            assert!(expected.event, "frame without an event was published");
            assert_eq!(row["source_t_us"].as_i64(), Some(expected.source));
            assert_eq!(row["trigger_t_us"].as_i64(), Some(expected.event_time));
            assert_eq!(row["event_ref"]["seq"].as_u64(), Some(id + 1));
            assert_eq!(row["frame"]["source_t_us"].as_i64(), Some(expected.source));
            assert_eq!(row["frame"]["recv_t_us"].as_i64(), Some(expected.receipt));
            assert_eq!(row["frame"]["id"]["sequence"].as_u64(), Some(id));
            assert_eq!(row["event_ref"]["stream"].as_str(), Some("input"));
            assert_eq!(self.stills.copies.values().find(|work| work.metadata.id.sequence.0 == id).unwrap().metadata.recv_t_us.0, expected.receipt);
            let file = row["file"].as_str().unwrap();
            assert!(files.insert(file.to_owned()), "distinct patterns reused a file");
            let mut decoder = png::Decoder::new(BufReader::new(fs::File::open(self.root.join("raw").join(file)).unwrap()))
                .read_info().unwrap();
            let mut bytes = vec![0; decoder.output_buffer_size().unwrap()];
            let info = decoder.next_frame(&mut bytes).unwrap();
            assert_eq!((info.width, info.height), (64, 48));
            assert_eq!(&bytes[..info.buffer_size()], expected.rgba.as_slice(), "wrong pixels for frame {id}");
        }
        assert_eq!(seen, wanted);
        assert_eq!(self.counters.new_images, wanted.len() as u64);
        assert_eq!(self.counters.dropped_at_processing, 0);
        assert_eq!(fs::read_dir(self.root.join("raw/images")).unwrap().count(), wanted.len());
        assert_eq!(self.stills.counters.selected_evicted, 0);
        assert_eq!(self.stills.counters.selected_rejected, 0);
        eprintln!("fixture saved {}/{} frames; ram peak {}; unconfirmed eviction/rejection {}/{}; {}",
            wanted.len(), self.expected.len(), self.stills.counters.ram_peak,
            self.stills.counters.unconfirmed_evicted, self.stills.counters.unconfirmed_rejected, self.root.display());
    }
}

#[test]
#[ignore = "Windows D3D hardware; native still history"]
fn r17_next_waits_for_a_late_frame_and_expires_at_ten_seconds() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let mut f = Fixture::new("next-ten-seconds");
    f.generate(1, false);
    let first = f.history.records.back().unwrap().metadata.clone();
    let interval = Interval { geometry: first.geometry.id, capture: first.id.epoch,
        admission: first.admission, elevated: false };
    let waiting = |at, tail| {
        let mut slot = Public::new(Trigger::Next, Role::Image, at, interval.geometry,
            interval.admission, State::Selected(Selected::AwaitNext(Some(tail))));
        slot.interval = Some(interval);
        slot
    };
    let at = first.recv_t_us;
    f.stills.public.push_back(waiting(at, first.id));
    for elapsed in [1_000_000, 2_164_323] {
        f.stills.select_waiting(&f.history, SessionTimeUs(at.0 + elapsed));
        assert!(matches!(&f.stills.public[0].state, State::Selected(Selected::AwaitNext(_))));
    }
    // Move the fixture clock without sleeping or changing capture deadlines.
    f.origin -= Duration::from_micros(2_164_337);
    f.generate(2, false);
    let next = f.history.records.back().unwrap().metadata.clone();
    assert!(next.source_t_us.0 > at.0 + 2_164_323);
    f.stills.select_waiting(&f.history, next.recv_t_us);
    assert!(matches!(&f.stills.public[0].state,
        State::Selected(Selected::Retained(frame)) if *frame == next.id));
    f.stills.public.push_back(waiting(next.recv_t_us, next.id));
    f.stills.select_waiting(&f.history, SessionTimeUs(next.recv_t_us.0 + 9_999_999));
    assert!(matches!(&f.stills.public[1].state, State::Selected(Selected::AwaitNext(_))));
    f.stills.select_waiting(&f.history, SessionTimeUs(next.recv_t_us.0 + 10_000_000));
    assert!(matches!(&f.stills.public[1].state,
        State::Selected(Selected::Missing(Missing::NoEligibleFrame))));
    fs::remove_dir_all(&f.root).unwrap();
}

#[test]
#[ignore = "Windows D3D hardware; native still history"]
fn delayed_next_poll_uses_the_first_arrival_before_expiring_an_empty_wait() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let mut f = Fixture::new("next-delayed-poll");
    f.generate(1, false);
    f.generate(2, false);
    let first = f.history.records.front().unwrap().metadata.clone();
    let last = &f.history.records.back().unwrap().metadata;
    let interval = Interval { geometry: first.geometry.id, capture: first.id.epoch,
        admission: first.admission, elevated: first.capture_source == crate::package::metadata::SelectedSourceKind::Elevated };
    let end = last.source_t_us;
    for (at, tail) in [(SessionTimeUs(first.source_t_us.0 - 1), None), (end, Some(last.id))] {
        let mut slot = Public::new(Trigger::Next, Role::Image, at, interval.geometry,
            interval.admission, State::Selected(Selected::AwaitNext(tail)));
        slot.interval = Some(interval);
        f.stills.public.push_back(slot);
    }
    f.stills.select_waiting(&f.history, SessionTimeUs(end.0 + NEXT_US));
    assert!(matches!(&f.stills.public[0].state,
        State::Selected(Selected::Retained(frame)) if *frame == first.id));
    assert!(matches!(&f.stills.public[1].state, State::Selected(Selected::Missing(Missing::NoEligibleFrame))));
    fs::remove_dir_all(&f.root).unwrap();
}

#[test]
#[ignore = "Windows D3D hardware; real PNG publication and pacing, up to 30 seconds"]
fn burst_twenty_frames_are_saved_with_original_times_and_pixels() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let mut fixture = Fixture::new("burst-twenty");
    fixture.produce(20, Duration::from_millis(50), |_| true);
    // Force delayed publication so replacing source time by save time is detected.
    thread::sleep(Duration::from_millis(200));
    fixture.drain_and_verify();
    fs::remove_dir_all(&fixture.root).unwrap();
}

#[test]
#[ignore = "Windows D3D hardware; 200 FPS synthetic source and real PNG files"]
fn high_rate_frames_without_events_lose_before_event_frames() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let mut fixture = Fixture::new("burst-selective");
    // First fill unresolved history, then insert ten approved events amid noise.
    // The writer is stalled throughout generation; all selected frames fit the 20 retained places.
    fixture.produce(64, Duration::from_millis(5), |id| (20..50).contains(&id) && id % 3 == 2);
    assert_eq!(fixture.expected.iter().filter_map(|(&id, e)| e.event.then_some(id)).collect::<Vec<_>>(),
        vec![20, 23, 26, 29, 32, 35, 38, 41, 44, 47]);
    assert!(fixture.stills.counters.unconfirmed_evicted > 0, "test never exercised category eviction");
    assert!(fixture.stills.counters.unconfirmed_rejected > 0, "test never exercised overload rejection");
    let dropped: Vec<_> = fixture.stills.copies.values().filter(|work| work.outcome().is_some()).collect();
    assert!(!dropped.is_empty());
    for frame in dropped {
        let id = frame.metadata.id.sequence.0;
        assert!(!fixture.expected[&id].event, "event frame {id} was lost");
        assert!(matches!(frame.outcome(), Some((SlotOutcome::Dropped { .. }, false))));
    }
    fixture.drain_and_verify();
    fs::remove_dir_all(&fixture.root).unwrap();
}

#[path = "stress.rs"]
mod stress;

#[path = "event_acceptance.rs"]
mod event_acceptance;
