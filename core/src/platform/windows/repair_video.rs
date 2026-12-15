//! Serial post-capture video repair. Reuses the native decoder, software encoder
//! scheduler/leases, H.264 checks and MP4 verification/publication owners.
use std::{path::Path, sync::Arc};

mod timing;
pub(super) use timing::bounds as container_bounds;
use windows::{core::Interface, Win32::Media::MediaFoundation::*};
use crate::protocol::SegmentId;
use super::{controller::WorkerSession, encode, encoder, h264, mp4, stage, unavailable, ProbeError};

#[derive(Clone, Copy, Debug)]
pub(super) struct Piece {
    pub source_index: usize,
    /// Segment-local retained timing, in 100 ns.
    pub pts: i64,
    pub duration: i64,
}

pub(super) struct Pictures<'a> {
    decoder: Option<mp4::Decoder>,
    expected: &'a [(i64, i64)],
    size: [u32; 2],
    next: usize,
}
impl<'a> Pictures<'a> {
    pub(super) fn open(path: &Path, expected: &'a [(i64, i64)], size: [u32; 2]) -> Result<Self, ProbeError> {
        Ok(Self { decoder: Some(mp4::Decoder::open(path, size, None)?), expected, size, next: 0 })
    }
    fn decode(&mut self, worker: &WorkerSession) -> Result<Option<IMFSample>, ProbeError> {
        let sample = self.decoder.as_mut().ok_or_else(|| unavailable("Repair decoder is closed"))?.next(&|| check(worker))?;
        let Some((sample, pts)) = sample else {
            if self.next != self.expected.len() { return Err(unavailable("Repair source ended before its frame index")); }
            return Ok(None);
        };
        let &(expected_pts, expected_duration) = self.expected.get(self.next)
            .ok_or_else(|| unavailable("Repair source contains an unindexed picture"))?;
        let duration = stage(unsafe { sample.GetSampleDuration() }, "Read the repair source duration")?;
        if duration <= 0 || pts.abs_diff(expected_pts) > 10_000 || duration.abs_diff(expected_duration) > 10_000 {
            return Err(unavailable("Repair source timing differs from its verified frame index"));
        }
        self.next += 1;
        Ok(Some(sample))
    }
    fn picture(&mut self, index: usize, worker: &WorkerSession) -> Result<Arc<[u8]>, ProbeError> {
        if self.decoder.is_none() { return Err(unavailable("Repair source decoder is already closed")); }
        if index < self.next { return Err(unavailable("Repair pictures are not in source order")); }
        loop {
            let current = self.next;
            let sample = self.decode(worker)?.ok_or_else(|| unavailable("Missing repair source picture"))?;
            if current == index {
                return nv12(&sample, self.size);
            }
        }
    }
    pub(super) fn finish(&mut self, worker: &WorkerSession) -> Result<(), ProbeError> {
        if self.decoder.is_some() {
            while self.decode(worker)?.is_some() {}
            self.decoder = None;
        }
        check(worker)
    }
}

fn nv12(sample: &IMFSample, size: [u32; 2]) -> Result<Arc<[u8]>, ProbeError> {
    let length = size[0].checked_mul(size[1]).and_then(|pixels| pixels.checked_add(pixels / 2))
        .ok_or_else(|| unavailable("Repair NV12 extent overflowed"))?;
    let buffer = stage(unsafe { sample.ConvertToContiguousBuffer() }, "Read repair NV12 bytes")?;
    if let Ok(layout) = buffer.cast::<IMF2DBuffer>() {
        if stage(unsafe { layout.GetContiguousLength() }, "Read repair NV12 layout")? != length {
            return Err(unavailable("Repair decoded NV12 extent differs from its geometry"));
        }
        let mut bytes = Arc::<[u8]>::new_uninit_slice(length as usize);
        let destination = Arc::get_mut(&mut bytes).ok_or_else(|| unavailable("Repair NV12 allocation is shared before initialization"))?;
        stage(unsafe { (layout.vtable().ContiguousCopyTo)(layout.as_raw(), destination.as_mut_ptr().cast::<u8>(), length).ok() },
            "Copy repair NV12 picture")?;
        // Successful ContiguousCopyTo initializes the exact validated length.
        return Ok(unsafe { bytes.assume_init() });
    }
    let (mut data, mut actual) = (std::ptr::null_mut(), 0);
    stage(unsafe { buffer.Lock(&mut data, None, Some(&mut actual)) }, "Lock repair NV12 picture")?;
    let copied = if !data.is_null() && actual == length {
        // IMFMediaBuffer owns `actual` readable bytes until Unlock.
        Ok(Arc::from(unsafe { std::slice::from_raw_parts(data, actual as usize) }))
    } else { Err(unavailable("Repair NV12 buffer is not tightly packed")) };
    stage(unsafe { buffer.Unlock() }, "Unlock repair NV12 picture")?;
    copied
}

pub(super) fn encode_run(pictures: &mut Pictures<'_>, pieces: &[Piece], path: &Path,
    segment: SegmentId, fps: u32, capacity: u64, worker: &WorkerSession) -> Result<mp4::SegmentToVerify, ProbeError> {
    check(worker)?;
    if pieces.is_empty() || pieces.len() as u64 > capacity { return Err(unavailable("Repair run exceeds its segment capacity")); }
    for (index, piece) in pieces.iter().enumerate() {
        if piece.pts < 0 || piece.duration <= 0 || (index != 0 && pieces[index - 1].pts.checked_add(pieces[index - 1].duration) != Some(piece.pts)) {
            return Err(unavailable("Repair run has invalid or discontinuous timing"));
        }
    }
    let size = pictures.size;
    crate::devlog::devlog!("approval_repair", "action=run segment={} width={} height={} retained_samples={} source_samples={} capacity={}",
        segment.0, size[0], size[1], pieces.len(), pictures.expected.len(), capacity);
    let encoder = encoder::for_repair(size, fps)?;
    let mut run = Run { pictures, pieces, path, worker, submitted: 0, received: 0,
        headers: h264::Headers::default(), mux: None };
    let encoded = encode::record(&encoder.transform, None, &mut run);
    let released = encoder.finish();
    let submitted = encoded?; released?;
    if submitted != pieces.len() || run.received != pieces.len() { return Err(unavailable("Repair encoder omitted retained pictures")); }
    let mux = run.mux.take().ok_or_else(|| unavailable("Repair run produced no MP4"))?;
    drop(run);
    // Keep the sole source reader for the next run. The caller closes it once
    // all runs of this source segment are finalized, then verifies their parts.
    let authorized_worker = worker.clone();
    mux.close(segment, pieces.iter().map(|piece| (piece.pts, piece.duration)).collect(), size,
        || worker.media_repair_deadline(), Box::new(move |_| authorized_worker.check_media_repair().is_ok()))?
        .ok_or_else(|| unavailable("Repair publication was interrupted"))

}
struct Run<'a, 'b> {
    pictures: &'a mut Pictures<'b>, pieces: &'a [Piece], path: &'a Path, worker: &'a WorkerSession,
    submitted: usize, received: usize, headers: h264::Headers, mux: Option<mp4::Recording>,
}
impl encode::EncodeOwner for Run<'_, '_> {
    fn observe_admission(&mut self) -> Result<bool, ProbeError> { check(self.worker)?; Ok(false) }
    fn next_frame(&mut self) -> Result<encode::Next, ProbeError> {
        check(self.worker)?;
        let Some(piece) = self.pieces.get(self.submitted) else { return Ok(encode::Next::End); };
        let input = self.pictures.picture(piece.source_index, self.worker)?;
        let first = self.submitted == 0; self.submitted += 1;
        Ok(encode::Next::Frame(encode::Picture { input: encode::Input::Memory(input), pts: piece.pts,
            duration: piece.duration, force_idr: first }))
    }
    fn prefix_drained(&mut self) -> Result<(), ProbeError> { check(self.worker) }
    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        check(self.worker)?;
        let piece = self.pieces.get(self.received).ok_or_else(|| unavailable("Repair encoder produced an extra sample"))?;
        if stage(unsafe { sample.GetSampleTime() }, "Read repair encoded timestamp")? != piece.pts {
            return Err(unavailable("Repair encoder changed picture order"));
        }
        let media = if self.received == 0 {
            let media = stage(unsafe { transform.GetOutputCurrentType(0) }, "Read repair H.264 format")?;
            self.headers.read_media_type(&media)?; Some(media)
        } else { None };
        let picture = self.headers.inspect(sample)?;
        if picture.b_slice { return Err(unavailable("Repair encoder produced a B-frame")); }
        if let Some(media) = media {
            let sequence = self.headers.segment_header(&picture)?;
            encoder::signal_color(&media)?;
            stage(unsafe { media.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &sequence) }, "Attach repair SPS/PPS")?;
            self.mux = Some(mp4::Recording::open(&media, self.path)?);
        }
        stage(unsafe { sample.SetSampleDuration(piece.duration) }, "Set retained repair duration")?;
        stage(unsafe { sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, piece.pts as u64) }, "Set repair DTS")?;
        stage(unsafe { sample.SetUINT32(&MFSampleExtension_CleanPoint, u32::from(picture.idr)) }, "Set repair IDR flag")?;
        self.mux.as_ref().ok_or_else(|| unavailable("Missing repair MP4 owner"))?.write(sample)?;
        self.received += 1;
        Ok(1)
    }
}
fn check(worker: &WorkerSession) -> Result<(), ProbeError> {
    worker.check_media_repair().map_err(|error| super::io_error("Continue recording repair", error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    const SIZE: [u32; 2] = [320, 240];
    fn time(index: usize, fps: u32) -> i64 { index as i64 * 10_000_000 / i64::from(fps) }
    struct Source {
        path: PathBuf, fps: u32, pattern: usize, sent: usize, received: usize, headers: h264::Headers,
        mux: Option<mp4::Recording>, non_idr: Vec<bool>,
    }
    impl encode::EncodeOwner for Source {
        fn observe_admission(&mut self) -> Result<bool, ProbeError> { Ok(false) }
        fn prefix_drained(&mut self) -> Result<(), ProbeError> { Ok(()) }
        fn next_frame(&mut self) -> Result<encode::Next, ProbeError> {
            if self.sent == 8 { return Ok(encode::Next::End); }
            let index = self.sent; self.sent += 1;
            let pixels = (SIZE[0] * SIZE[1]) as usize;
            let mut nv12 = vec![128; pixels * 3 / 2];
            // High-luminance frame 3 is the forbidden visual marker.
            let picture = index ^ self.pattern;
            for (position, y) in nv12[..pixels].iter_mut().enumerate() {
                let band = (position % SIZE[0] as usize) * 3 / SIZE[0] as usize;
                *y = if picture == 3 { 220 } else if picture & (1 << band) != 0 { 160 } else { 40 };
            }
            Ok(encode::Next::Frame(encode::Picture { input: encode::Input::Memory(Arc::from(nv12)),
                pts: time(index, self.fps), duration: time(index + 1, self.fps) - time(index, self.fps), force_idr: index == 0 }))
        }
        fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
            let media = if self.received == 0 {
                let media = stage(unsafe { transform.GetOutputCurrentType(0) }, "Read fixture source type")?;
                self.headers.read_media_type(&media)?; Some(media)
            } else { None };
            let picture = self.headers.inspect(sample)?;
            assert!(!picture.b_slice);
            self.non_idr.push(!picture.idr);
            if let Some(media) = media {
                let header = self.headers.segment_header(&picture)?;
                encoder::signal_color(&media)?;
                stage(unsafe { media.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &header) }, "Set fixture source headers")?;
                self.mux = Some(mp4::Recording::open(&media, &self.path)?);
            }
            let pts = time(self.received, self.fps);
            assert_eq!(unsafe { sample.GetSampleTime() }.unwrap(), pts);
            stage(unsafe { sample.SetSampleDuration(time(self.received + 1, self.fps) - pts) }, "Set fixture source duration")?;
            stage(unsafe { sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, pts as u64) }, "Set fixture source DTS")?;
            stage(unsafe { sample.SetUINT32(&MFSampleExtension_CleanPoint, u32::from(picture.idr)) }, "Set fixture source IDR")?;
            self.mux.as_ref().unwrap().write(sample)?; self.received += 1; Ok(1)
        }
    }
    // Three broad luma bands encode the index; interiors avoid codec edge ringing.
    // Distances of 120 distinguish every neighbor even with a tolerance of 15.
    fn verify_picture(sample: &IMFSample, index: usize) {
        let pixels = nv12(sample, SIZE).unwrap_or_else(|e| panic!("{e}"));
        let width = SIZE[0] as usize;
        for band in 0..3 {
            let start = width * band / 3 + 16;
            let end = width * (band + 1) / 3 - 16;
            let mut sum = 0u64;
            for row in 16..SIZE[1] as usize - 16 {
                sum += pixels[row * width + start..row * width + end].iter().map(|y| u64::from(*y)).sum::<u64>();
            }
            let mean = sum / ((SIZE[1] as usize - 32) * (end - start)) as u64;
            let expected = if index == 3 { 220 } else if index & (1 << band) != 0 { 160 } else { 40 };
            assert!(mean.abs_diff(expected) <= 15, "wrong picture: index={index} band={band} mean={mean} expected={expected}");
        }
    }
    struct Directory(PathBuf);
    impl Drop for Directory { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
    struct DiskHeartbeat(Option<std::sync::mpsc::Sender<()>>, Option<std::thread::JoinHandle<()>>);
    impl Drop for DiskHeartbeat {
        fn drop(&mut self) { self.0.take(); if let Some(thread) = self.1.take() { let _ = thread.join(); } }
    }
    #[test]
    #[ignore = "manual Windows native H.264 repair qualification; does real encode, repair and decode"]
    fn repair_non_idr_chain_and_whole_frame_exclusion() {
        for fps in [10, 30] {
            #[cfg(feature = "dev-log")]
            super::super::video_diagnostics::fixture_begin();
            native_repair(fps);
            #[cfg(feature = "dev-log")]
            super::super::video_diagnostics::fixture_end("mp4_repair_fps", fps as usize, 0);
        }
    }
    fn fixture_writer(path: PathBuf, fps: u32) -> (mp4::Recording, Vec<bool>) {
        patterned_writer(path, fps, 0)
    }
    fn patterned_writer(path: PathBuf, fps: u32, pattern: usize) -> (mp4::Recording, Vec<bool>) {
        let encoder = encoder::for_repair(SIZE, fps).unwrap_or_else(|e| panic!("{e}"));
        let mut source = Source { path, fps, pattern, sent: 0, received: 0,
            headers: h264::Headers::default(), mux: None, non_idr: Vec::new() };
        assert_eq!(encode::record(&encoder.transform, None, &mut source).unwrap_or_else(|e| panic!("{e}")), 8);
        encoder.finish().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(source.non_idr.len(), 8);
        (source.mux.take().unwrap(), source.non_idr)
    }

    #[test]
    #[ignore = "manual Windows Media Foundation qualification with real PNG owner and MP4 writers"]
    fn consecutive_finish_jobs_on_one_monitor() {
        use crate::package::metadata::AttemptLayout;
        use std::time::Duration;
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let _runtime = super::super::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = Directory(std::env::temp_dir().join(format!("screen-fix-finish-{}-{nonce}", std::process::id())));
        let root = directory.0.clone();
        std::fs::create_dir_all(root.join("raw")).unwrap();
        let (png, rows, worker) = super::super::still_png::Worker::new(1);
        let (ingress, journal) = worker.fixture_journal(root.join("raw/stills.jsonl"));
        drop(rows);
        let (ready, endpoint) = std::sync::mpsc::sync_channel(1);
        let owner = std::thread::spawn(move || {
            let session = WorkerSession::still_fixture(root.clone());
            let layout = AttemptLayout::still_fixture(root);
            worker.run_fixture(&layout, ingress, &session, |finish| {
                assert!(ready.send(finish).is_ok());
                Ok(())
            }).2.unwrap_or_else(|e| panic!("{e}"));
        });
        let finish = endpoint.recv_timeout(Duration::from_secs(30)).unwrap().bind().unwrap_or_else(|e| panic!("{e}"));
        let (send, results) = std::sync::mpsc::channel();
        for number in [1, 2] {
            let path = directory.0.join(format!("{number}.mp4"));
            let expected = (0..8).map(|i| (time(i, 30), time(i + 1, 30) - time(i, 30))).collect();
            eprintln!("PERF_LAST phase=finish_encode segment={number}");
            let job = fixture_writer(path.clone(), 30).0.into_finish_job(SegmentId(number), expected, SIZE,
                #[cfg(feature = "dev-log")] [1, 1, u64::from(number)]);
            let send = send.clone();
            eprintln!("PERF_LAST phase=finish_send segment={number}");
            finish.fixture(job, send);
        }
        drop(send);
        drop(finish);
        drop(png);
        for number in [1, 2] {
            let path = directory.0.join(format!("{number}.mp4"));
            eprintln!("PERF_LAST phase=finish_receive segment={number}");
            let part = results.recv_timeout(Duration::from_secs(30)).unwrap()
                .unwrap_or_else(|e| panic!("{e}")).unwrap();
            assert_eq!(part.segment, SegmentId(number));
            eprintln!("PERF_LAST phase=finish_publish segment={number}");
            let verified = part.for_recording(|| None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let published = verified.publish(|| None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let timing: Vec<_> = (0..8).map(|i| (time(i, 30), time(i + 1, 30) - time(i, 30))).collect();
            assert_eq!(published.timing, timing);
            assert_eq!(published.local_end_100ns, time(8, 30));
            assert!(published.bytes > 0);
            assert_eq!(std::fs::metadata(&path).unwrap().len(), published.bytes);
        }
        owner.join().unwrap();
        assert!(matches!(results.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
        journal.finish().unwrap();
        for number in [1, 2] {
            eprintln!("PERF_LAST phase=finish_check_file segment={number}");
            verify_fixture_file(&directory.0.join(format!("{number}.mp4")), 30);
        }
    }

    // Check the bytes after publication independently of the submitted timing table.
    fn verify_fixture_file(path: &std::path::Path, fps: u32) {
        verify_pattern(path, fps, 0);
    }
    fn verify_pattern(path: &std::path::Path, fps: u32, pattern: usize) {
        let mut decoder = mp4::Decoder::open(path, SIZE, None).unwrap_or_else(|e| panic!("{e}"));
        for index in 0..8 {
            let (sample, pts) = decoder.next(&|| Ok(())).unwrap_or_else(|e| panic!("{e}")).unwrap();
            assert!(pts.abs_diff(time(index, fps)) <= 1);
            verify_picture(&sample, index ^ pattern);
        }
        assert!(decoder.next(&|| Ok(())).unwrap_or_else(|e| panic!("{e}")).is_none());
    }

    fn finish_directory(label: &str) -> Directory {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = Directory(std::env::temp_dir().join(format!("screen-fix-{label}-{}-{nonce}", std::process::id())));
        std::fs::create_dir(&dir.0).unwrap();
        dir
    }

    fn finish_job(path: PathBuf, number: u32, pattern: usize) -> mp4::FinishJob {
        let expected = (0..8).map(|i| (time(i, 30), time(i + 1, 30) - time(i, 30))).collect();
        patterned_writer(path, 30, pattern).0.into_finish_job(SegmentId(number), expected, SIZE,
            #[cfg(feature = "dev-log")] [1 + pattern as u64, 1, u64::from(number)])
    }

    #[test]
    #[ignore = "Windows native MP4 ownership on overflow, deadline, unwind and close"]
    fn finish_release_on_both_mta_owners() {
        use std::{sync::mpsc, thread, time::{Duration, Instant}};
        use super::super::pipeline::channel::CAPACITY;
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let _runtime = super::super::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        let timeout = Duration::from_secs(60);
        for unwind in [false, true] {
            let directory = finish_directory("release");
            let (ready, endpoint) = mpsc::channel();
            let (resume, wait) = mpsc::channel();
            let (records, events) = mpsc::channel();
            let (reply, results) = mpsc::channel();
            let png = thread::spawn(move || {
                let (send, mut queue) = mp4::handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
                assert!(ready.send(send).is_ok());
                wait.recv_timeout(timeout).unwrap();
                queue.service(|| {
                    if unwind { panic!("fixture failure with an active writer"); }
                    Some(Instant::now())
                }, #[cfg(feature = "dev-log")] None, #[cfg(feature = "dev-log")] 0);
            });
            let owner = png.thread().id();
            let sender = endpoint.recv_timeout(timeout).unwrap();
            let port = sender.clone().bind().unwrap_or_else(|e| panic!("{e}"));
            let count = if unwind { 3 } else { CAPACITY as u32 + 2 };
            let make = |n| finish_job(directory.0.join(format!("{n}.mp4")), n, 0).observe(records.clone());
            let check = |n, id| assert_eq!(events.recv_timeout(timeout).unwrap(), (SegmentId(n), id, true));
            drop(make(0));
            check(0, thread::current().id());
            for n in 1..=count { port.fixture(make(n), reply.clone()); }
            if !unwind {
                check(1, thread::current().id());
                check(2, thread::current().id());
            }
            assert!(events.try_recv().is_err());
            resume.send(()).unwrap();
            let outcome = png.join();
            if unwind {
                assert_eq!(outcome.unwrap_err().downcast_ref::<&str>().copied(), Some("fixture failure with an active writer"));
            } else {
                outcome.unwrap();
                assert!(matches!(results.recv_timeout(timeout), Ok(Err(e)) if matches!(e.kind, super::super::ProbeKind::PublicationDeadline)));
            }
            for n in (if unwind { 1 } else { 3 })..=count { check(n, owner); }
            port.fixture(make(count + 1), reply.clone());
            check(count + 1, thread::current().id());
            drop(port);
            thread::spawn(move || drop(sender)).join().unwrap();
            drop(reply);
            drop(records);
            assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
            assert!(matches!(results.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
            assert!(std::fs::read_dir(&directory.0).unwrap().all(|p| p.unwrap().path().extension().unwrap() != "mp4"));
        }
    }

    #[test]
    #[ignore = "Windows native two-monitor MP4 handoff with PNG held until both producers advance"]
    fn same_segment_numbers_on_two_monitors() {
        use std::{sync::mpsc, thread, time::Duration};
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let _runtime = super::super::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        let (sender, mut png) = mp4::handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
        let directory = finish_directory("monitors");
        let (records, events) = mpsc::channel();
        let mut videos = Vec::new();
        for pattern in [0, 7] {
            let sender = sender.clone();
            let records = records.clone();
            let root = directory.0.clone();
            videos.push(thread::spawn(move || {
                let video = sender.bind().unwrap_or_else(|e| panic!("{e}"));
                let (reply, results) = mpsc::channel();
                for n in 1..=2 {
                    let path = root.join(format!("m{pattern}-s{n}.mp4"));
                    video.fixture(finish_job(path, n, pattern).observe(records.clone()), reply.clone());
                }
                (pattern, results)
            }));
        }
        drop(sender);
        drop(records);
        let routes: Vec<_> = videos.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(events.try_recv().is_err());
        for _ in 0..4 {
            png.service(|| None, #[cfg(feature = "dev-log")] None, #[cfg(feature = "dev-log")] 0);
        }
        assert!(png.is_drained());
        let mut ids = Vec::new();
        for (id, owner, mta) in events.try_iter() {
            assert!(mta && owner == thread::current().id());
            ids.push(id.0);
        }
        ids.sort_unstable();
        assert_eq!(ids, [1, 1, 2, 2]);
        for (pattern, results) in routes {
            for n in 1..=2 {
                let part = results.recv_timeout(Duration::from_secs(30)).unwrap().unwrap_or_else(|e| panic!("{e}")).unwrap();
                assert_eq!(part.segment, SegmentId(n));
                let verified = part.for_recording(|| None).unwrap_or_else(|e| panic!("{e}")).unwrap();
                let published = verified.publish(|| None).unwrap_or_else(|e| panic!("{e}")).unwrap();
                assert_eq!(published.local_end_100ns, time(8, 30));
                verify_pattern(&directory.0.join(format!("m{pattern}-s{n}.mp4")), 30, pattern);
            }
            assert!(matches!(results.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        }
    }

    fn native_repair(fps: u32) {
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let _runtime = super::super::mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = Directory(std::env::temp_dir().join(format!("screen-fix-codec-repair-{}-{nonce}", std::process::id())));
        std::fs::create_dir(&directory.0).unwrap();
        let original = directory.0.join("source.mp4");
        let expected = (0..8).map(|i| (time(i, fps), time(i + 1, fps) - time(i, fps))).collect::<Vec<_>>();
        let (mux, non_idr) = fixture_writer(original.clone(), fps);
        assert!(non_idr[2..=4].iter().all(|non_idr| *non_idr),
            "fixture must exercise non-IDR pictures at the split, removed picture and retained successor");
        mux.close(SegmentId(1), expected.clone(), SIZE, || None, Box::new(|_| true))
            .unwrap_or_else(|e| panic!("{e}")).unwrap().publish(None, &|| None).unwrap_or_else(|e| panic!("{e}")).unwrap();
        let original_bytes = std::fs::read(&original).unwrap();
        verify_fixture_file(&original, fps);
        let worker = WorkerSession::still_fixture(directory.0.clone());
        worker.fixture_repair_ready(); worker.begin_repair().unwrap();
        let (stop, receive) = std::sync::mpsc::channel();
        let monitor = worker.clone();
        let thread = std::thread::spawn(move || {
            while receive.recv_timeout(std::time::Duration::from_millis(100)).is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout) {
                monitor.fixture_repair_disk();
            }
        });
        let _heartbeat = DiskHeartbeat(Some(stop), Some(thread));
        // A boundary inside picture 3 now removes the whole picture. Keep
        // both neighbors, including non-IDR 2 and 4, at their original times.
        let ranges = [0..3, 4..8];
        let mut pictures = Pictures::open(&original, &expected, SIZE).unwrap_or_else(|e| panic!("{e}"));
        let mut pending = Vec::new();
        for (index, range) in ranges.into_iter().enumerate() {
            let origin = time(range.start, fps).div_euclid(10) * 10;
            let pieces = range.map(|i| Piece { source_index: i,
                pts: time(i, fps) - origin, duration: time(i + 1, fps) - time(i, fps) }).collect::<Vec<_>>();
            let path = directory.0.join(format!("repaired-{index}.mp4"));
            let part = encode_run(&mut pictures, &pieces, &path, SegmentId(index as u32+2), fps, 8, &worker)
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(pictures.next, pieces.last().unwrap().source_index + 1,
                "closing a run must not drain or reopen the source decoder");
            let previous = pieces.last().unwrap().source_index;
            assert!(pictures.picture(previous, &worker).is_err());
            assert_eq!(pictures.next, previous + 1);
            pending.push((path, part, pieces, origin));
        }
        pictures.finish(&worker).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(pictures.next, 8, "source is consumed exactly once");
        drop(pictures);
        let mut verified = 0_usize;
        for (path, mut part, pieces, origin) in pending {
            part.check_short_index(fps);
            let published = part.publish(None, &|| None).unwrap_or_else(|e| panic!("{e}")).unwrap();
            let actual = container_bounds(&path, pieces.len(), &|| Ok(())).unwrap();
            let mut decoder = mp4::Decoder::open(&path, SIZE, None).unwrap_or_else(|e| panic!("{e}"));
            for (index, piece) in pieces.iter().enumerate() {
                let (sample, pts) = decoder.next(&|| Ok(())).unwrap_or_else(|e| panic!("{e}")).unwrap();
                assert_eq!(pts, published.timing[index].0);
                assert!(pts.abs_diff(piece.pts) <= mp4::TIMING_TOLERANCE_100NS);
                verify_picture(&sample, piece.source_index);
                verified += 1;
                // The forbidden interior is deliberately not on either time
                // grid. Rational container endpoints must also exclude it.
                let forbidden = (time(3, fps) + 12_345, time(4, fps) - 12_345);
                assert!(origin + actual[index].1 <= forbidden.0 || origin + actual[index].0 >= forbidden.1);
            }
            assert!(decoder.next(&|| Ok(())).unwrap_or_else(|e| panic!("{e}")).is_none());
        }
        assert_eq!(std::fs::read(&original).unwrap(), original_bytes, "staging must preserve originals");
        println!("PERF_LAST phase=mp4_repaired fps={fps} original={} verified={verified}", expected.len());
        assert_eq!(verified, expected.len() - 1);
        super::super::live_repair::tests::native_transactions(&original, fps, |path, samples| {
            let mut decoder = mp4::Decoder::open(path, SIZE, None).unwrap_or_else(|e| panic!("{e}"));
            for &(source, expected_pts) in samples {
                let (sample, pts) = decoder.next(&|| Ok(())).unwrap_or_else(|e| panic!("{e}")).unwrap();
                assert!(pts.abs_diff(expected_pts) <= mp4::TIMING_TOLERANCE_100NS);
                verify_picture(&sample, source);
            }
            assert!(decoder.next(&|| Ok(())).unwrap_or_else(|e| panic!("{e}")).is_none());
        });
    }
}
