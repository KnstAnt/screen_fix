pub(super) mod handoff;

use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
};

use windows::{
    Win32::{
        Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, WIN32_ERROR},
        Media::MediaFoundation::*,
    },
    core::PCWSTR,
};

use crate::protocol::SegmentId;

use super::{ProbeError, ProbeKind, io_error, mf, stage, unavailable, wide};

const REVOKED: &str = "The elevated video prefix was revoked before publication";
/// Renames retried after a transient sharing or lock violation.
const RENAME_RETRIES: u32 = 5;
const RENAME_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);
/// The tolerance between decoded and planned timing, in 100 ns (1 ms).
pub(super) const TIMING_TOLERANCE_100NS: u64 = 10_000;

pub(super) struct Recording {
    writer: IMFSinkWriter,
    stream: u32,
    pending: PathBuf,
    path: PathBuf,
}

/// Still local to Video until submitted through its bound port.
pub(super) struct FinishJob {
    writer: IMFSinkWriter,
    part: FinishPart,
}

struct FinishPart {
    #[cfg(test)] witness: Option<ReleaseWitness>,
    #[cfg(feature = "dev-log")] key: [u64; 3],
    #[cfg(feature = "dev-log")] offered: std::time::Instant,
    pending: PathBuf,
    path: PathBuf,
    segment: SegmentId,
    expected: Vec<(i64, i64)>,
    size: [u32; 2],
}

// This field follows the writer in both local and queued jobs. In the
// service path the remaining fields outlive finish_part, including unwind.
// Observe ownership teardown, without retaining a second COM reference.
#[cfg(test)]
struct ReleaseWitness(SegmentId, std::sync::mpsc::Sender<(SegmentId, std::thread::ThreadId, bool)>);

#[cfg(test)]
impl Drop for ReleaseWitness {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Com::{CoGetApartmentType, APTTYPE_MTA};
        let (mut apartment, mut qualifier) = (0, 0);
        // SAFETY: both out parameters point to live, distinct stack slots.
        let hr = unsafe { CoGetApartmentType(&mut apartment, &mut qualifier) };
        let _ = self.1.send((self.0, std::thread::current().id(), hr >= 0 && apartment == APTTYPE_MTA));
    }
}

#[cfg(test)]
impl FinishJob {
    pub(super) fn observe(mut self, route: std::sync::mpsc::Sender<(SegmentId, std::thread::ThreadId, bool)>) -> Self {
        self.part.witness = Some(ReleaseWitness(self.part.segment, route));
        self
    }
}

impl FinishPart {
    fn finish(self, writer: IMFSinkWriter, deadline: impl FnMut() -> Option<std::time::Instant>) -> Result<Option<SegmentToVerify>, ProbeError> {
        finish_part(writer, self.pending, self.path, self.segment, self.expected, self.size, deadline, None,
            #[cfg(feature = "dev-log")] self.key)
    }
}

pub(super) const DEADLINE: &str = "The MP4 publication deadline expired";

/// A finalized, flushed part with its sample index and publication authorization.
pub(super) struct SegmentToVerify {
    pub segment: SegmentId,
    pending: PathBuf,
    path: PathBuf,
    /// The planned (PTS, duration) of each indexed picture, in 100 ns.
    expected: Vec<(i64, i64)>,
    size: [u32; 2],
    /// Whether the media, with the decoded end once known, is still authorized.
    authorized: Option<Box<dyn Fn(Option<i64>) -> bool + Send>>,
}

/// Published sample timing and byte extent.
pub(super) struct Published {
    pub local_end_100ns: i64,
    pub bytes: u64,
    pub timing: Vec<(i64, i64)>,
}

impl Recording {
    pub(super) fn open(media_type: &IMFMediaType, path: &Path) -> Result<Self, ProbeError> {
        let pending = path.with_extension("mp4.part");
        let path = path.to_owned();
        let filename = wide(&pending);
        // Container attributes select MP4 for the .part file. Identical compressed
        // media types preserve the existing bitstream.
        let settings = mf::attributes(3)?;
        stage(unsafe {
            settings.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
        }, "Select the MP4 container")?;
        stage(unsafe {
            settings.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1)
        }, "Disable MP4 sink media converters")?;
        stage(unsafe {
            settings.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
        }, "Configure compressed H.264 MP4 passthrough")?;
        let writer = mf::sink_writer(PCWSTR(filename.as_ptr()), Some(&settings))?;
        let stream = stage(unsafe { writer.AddStream(media_type) }, "Add an H.264 stream to the MP4")?;
        stage(
            unsafe { writer.SetInputMediaType(stream, media_type, None) },
            "Negotiate H.264 for the MP4",
        )?;
        stage(unsafe { writer.BeginWriting() }, "Begin writing the MP4")?;
        Ok(Self { writer, stream, pending, path })
    }

    pub(super) fn write(&self, sample: &IMFSample) -> Result<(), ProbeError> {
        stage(unsafe { self.writer.WriteSample(self.stream, sample) }, "Write an H.264 sample to the MP4")
    }

    pub(super) fn discard(self) -> Result<(), ProbeError> {
        drop(self.writer);
        remove_part(&self.pending)
    }

    /// Synchronous close for repair-generated parts. Recording rotation uses into_finish_job.
    pub(super) fn close(
        self, segment: SegmentId, expected: Vec<(i64, i64)>, size: [u32; 2],
        deadline: impl Fn() -> Option<std::time::Instant>, authorized: Box<dyn Fn(Option<i64>) -> bool + Send>,
    ) -> Result<Option<SegmentToVerify>, ProbeError> {
        finish_part(self.writer, self.pending, self.path, segment, expected, size, deadline, Some(authorized),
            #[cfg(feature = "dev-log")] [0, 0, u64::from(segment.0)])
    }

    pub fn into_finish_job(self, segment: SegmentId, expected: Vec<(i64, i64)>, size: [u32; 2],
        #[cfg(feature = "dev-log")] key: [u64; 3],
    ) -> FinishJob {
        FinishJob { writer: self.writer, part: FinishPart {
            #[cfg(test)] witness: None,
            #[cfg(feature = "dev-log")] key,
            #[cfg(feature = "dev-log")] offered: std::time::Instant::now(),
            pending: self.pending, path: self.path, segment, expected, size,
        } }
    }
}

fn finish_part(writer: IMFSinkWriter, pending: PathBuf, path: PathBuf, segment: SegmentId,
    expected: Vec<(i64, i64)>, size: [u32; 2], mut deadline: impl FnMut() -> Option<std::time::Instant>,
    authorized: Option<Box<dyn Fn(Option<i64>) -> bool + Send>>,
    #[cfg(feature = "dev-log")] key: [u64; 3],
) -> Result<Option<SegmentToVerify>, ProbeError> {
    let mut check = || {
        if authorized.as_ref().is_some_and(|permit| !permit(None)) { return Err(revoked()); }
        check_deadline_value(deadline())
    };
    let closed = (|| {
        check()?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("mp4", "phase=before_finalize key={key:?} samples={}", expected.len());
        #[cfg(all(feature = "dev-log", test))]
        eprintln!("PERF_LAST phase=before_finalize key={key:?} samples={}", expected.len());
        crate::platform::windows::trace_result!(Mp4Finalize, key, {
            stage(unsafe { writer.Finalize() }, "Finalize the MP4")
        })?;
        {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("mp4", "phase=finalized key={key:?}");
            #[cfg(all(feature = "dev-log", test))]
            eprintln!("PERF_LAST phase=finalized key={key:?}");
            #[cfg(feature = "dev-log")]
            let _release = super::video_diagnostics::owner_span(super::video_diagnostics::Stage::Mp4Release, key);
            drop(writer);
        }
        check()?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("mp4", "phase=writer_released key={key:?}");
        #[cfg(all(feature = "dev-log", test))]
        eprintln!("PERF_LAST phase=writer_released key={key:?}");
        crate::platform::windows::trace_result!(Mp4Sync, key, {
            fs::OpenOptions::new().write(true).open(&pending).and_then(|file| file.sync_all())
                .map_err(|error| io_error("Flush the finalized MP4", error))
        })?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("mp4", "phase=synced key={key:?}");
        check()
    })();
    Ok(unless_revoked(closed, &pending)?.map(|()| SegmentToVerify {
        segment, pending, path, expected, size, authorized,
    }))
}

fn check_deadline(deadline: &impl Fn() -> Option<std::time::Instant>) -> Result<(), ProbeError> {
    check_deadline_value(deadline())
}

fn check_deadline_value(deadline: Option<std::time::Instant>) -> Result<(), ProbeError> {
    if deadline.is_some_and(|limit| std::time::Instant::now() >= limit) {
        return Err(unavailable(DEADLINE).with_kind(ProbeKind::PublicationDeadline));
    }
    Ok(())
}

fn revoked() -> ProbeError {
    unavailable(REVOKED).with_kind(ProbeKind::Revoked)
}

/// A revoked part is removed: `Ok(None)`.
fn unless_revoked<T>(result: Result<T, ProbeError>, pending: &Path) -> Result<Option<T>, ProbeError> {
    match result {
        Err(error) if error.kind() == ProbeKind::Revoked => { remove_part(pending)?; Ok(None) }
        result => result.map(Some),
    }
}

/// Verified bytes remain in the existing .part until their bundled rows reach
/// the publication owner. Dropping this value leaves an unpublished part, as
/// the existing unverified/abandoned path does; no disk work runs in Drop.
pub(super) struct Verified {
    part: SegmentToVerify,
    pub timing: Published,
}

#[cfg(test)]
pub(super) fn verified_copy(original: &Path, path: PathBuf, segment: SegmentId,
    expected: Vec<(i64, i64)>, size: [u32; 2]) -> Verified {
    released_copy(original, path, segment, expected, size)
        .for_recording(|| None).unwrap_or_else(|error| panic!("{error}")).unwrap()
}

#[cfg(test)]
pub(super) fn released_copy(original: &Path, path: PathBuf, segment: SegmentId,
    expected: Vec<(i64, i64)>, size: [u32; 2]) -> SegmentToVerify {
    let pending = path.with_extension("mp4.part");
    fs::copy(original, &pending).unwrap();
    SegmentToVerify { segment, pending, path, expected, size, authorized: Some(Box::new(|end| {
        assert!(end.is_some(), "ordinary rotation must not run a decoder verification");
        true
    })) }
}

impl SegmentToVerify {
    #[cfg(test)]
    pub(super) fn check_short_index(&mut self, fps: u32) {
        let last = self.expected.pop().expect("nonempty encoded replacement");
        let result = self.verify_media(None, &|| None);
        self.expected.push(last);
        let unindexed = matches!(result, Err(error) if error.stage == "The MP4 contains an unindexed frame");
        println!("PERF_LAST phase=mp4_index fps={fps} segment={} expected_unindexed=true actual_unindexed={unindexed} published={}",
            self.segment.0, self.path.exists());
        assert!(unindexed);
        assert!(self.pending.is_file() && !self.path.exists());
    }

    pub(super) fn for_recording(mut self, deadline: impl FnOnce() -> Option<std::time::Instant>) -> Result<Option<Verified>, ProbeError> {
        let &(pts, duration) = self.expected.last().ok_or_else(|| unavailable("The finalized MP4 has no samples"))?;
        let end = pts.checked_add(duration).ok_or_else(|| unavailable("The MP4 sample end overflowed"))?;
        if self.authorized.as_ref().is_some_and(|check| !check(Some(end))) {
            remove_part(&self.pending)?;
            return Ok(None);
        }
        check_deadline_value(deadline())?;
        let bytes = fs::metadata(&self.pending).map_err(|error| io_error("Inspect the finalized MP4 extent", error))?.len();
        if bytes == 0 { return Err(unavailable("The finalized MP4 file is empty")); }
        let timing = Published { local_end_100ns: end, bytes, timing: std::mem::take(&mut self.expected) };
        Ok(Some(Verified { part: self, timing }))
    }

    pub(super) fn publish(
        self, decoder: Option<&IMFDXGIDeviceManager>, deadline: &impl Fn() -> Option<std::time::Instant>,
    ) -> Result<Option<Published>, ProbeError> {
        let Some(verified) = self.verify(decoder, deadline)? else { return Ok(None); };
        verified.publish(deadline)
    }

    pub(super) fn verify(
        self, decoder: Option<&IMFDXGIDeviceManager>, deadline: &impl Fn() -> Option<std::time::Instant>,
    ) -> Result<Option<Verified>, ProbeError> {
        let timing = unless_revoked(self.verify_media(decoder, deadline), &self.pending)?;
        Ok(timing.map(|timing| Verified { part: self, timing }))
    }

    fn verify_media(
        &self, decoder: Option<&IMFDXGIDeviceManager>, deadline: &impl Fn() -> Option<std::time::Instant>,
    ) -> Result<Published, ProbeError> {
        let decoded_end = Cell::new(None);
        let check = || {
            if self.authorized.as_ref().is_some_and(|check| !check(decoded_end.get())) { return Err(revoked()); }
            check_deadline(deadline)
        };
        let mut timing = self.expected.clone();
        let hardware = decoder.map(|decoder| verify_decoded_frames(&self.pending, &mut timing, self.size, &check, Some(decoder)));
        let end = match hardware {
            Some(Ok(end)) => end,
            _ => {
                check()?;
                timing.clone_from(&self.expected);
                verify_decoded_frames(&self.pending, &mut timing, self.size, &check, None)?
            }
        };
        decoded_end.set(Some(end));
        let bytes = fs::metadata(&self.pending).map_err(|error| io_error("Inspect the verified MP4 extent", error))?.len();
        if bytes == 0 { return Err(unavailable("The verified MP4 file is empty")); }
        check()?;
        Ok(Published { local_end_100ns: end, bytes, timing })
    }
}

impl Verified {
    pub(super) fn discard(self) -> Result<Option<Published>, ProbeError> {
        remove_part(&self.part.pending)?;
        Ok(None)
    }

    pub(super) fn publish(self, mut deadline: impl FnMut() -> Option<std::time::Instant>) -> Result<Option<Published>, ProbeError> {
        let Self { part, timing } = self;
        #[cfg(feature = "dev-log")]
        let _publication = super::video_diagnostics::owner_span(super::video_diagnostics::Stage::Mp4Publish,
            [0, 0, u64::from(part.segment.0)]);
        let result = (|| {
            let mut retries = 0;
            loop {
                // A transient sharing violation can outlive repair authorization.
                if part.authorized.as_ref().is_some_and(|check| !check(Some(timing.local_end_100ns))) { return Err(revoked()); }
                check_deadline_value(deadline())?;
                match fs::rename(&part.pending, &part.path) {
                    Ok(()) => return Ok(timing),
                    Err(error) if retries < RENAME_RETRIES && transient_lock(&error) => {
                        retries += 1;
                        let limit = deadline();
                        check_deadline_value(limit)?;
                        let delay = limit.map_or(RENAME_RETRY_DELAY,
                            |limit| RENAME_RETRY_DELAY.min(limit.saturating_duration_since(std::time::Instant::now())));
                        std::thread::sleep(delay);
                    }
                    Err(error) => return Err(io_error("Publish the MP4", error)),
                }
            }
        })();
        unless_revoked(result, &part.pending)
    }
}

#[test]
fn revoked_repair_is_not_renamed_after_a_sharing_violation() {
    use std::os::windows::fs::OpenOptionsExt;
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let path = std::env::temp_dir().join(format!("screen-fix-retry-{}-{nonce}.mp4", std::process::id()));
    let pending = path.with_extension("mp4.part");
    let file = fs::OpenOptions::new().write(true).create_new(true).share_mode(0).open(&pending).unwrap();
    let lock = Cell::new(Some(file));
    let first = Cell::new(true);
    let part = SegmentToVerify {
        segment: SegmentId(1), pending: pending.clone(), path: path.clone(),
        expected: Vec::new(), size: [16, 16],
        authorized: Some(Box::new(move |_| {
            if first.replace(false) { return true; }
            drop(lock.take());
            false
        })),
    };
    let timing = Published { local_end_100ns: 1, bytes: 0, timing: Vec::new() };
    let result = Verified { part, timing }.publish(|| None);
    let removed = !pending.exists() && !path.exists();
    let _ = fs::remove_file(&pending);
    let _ = fs::remove_file(&path);
    assert!(matches!(result, Ok(None)));
    assert!(removed);
}

/// Another process, such as an indexer or a scanner, briefly holds the part.
fn transient_lock(error: &std::io::Error) -> bool {
    error.raw_os_error().and_then(|code| u32::try_from(code).ok())
        .is_some_and(|code| matches!(WIN32_ERROR(code), ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION))
}

fn remove_part(path: &Path) -> Result<(), ProbeError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error("Remove the revoked MP4 part", error)),
    }
}

/// The decode part of gate 2 for a published segment (M1-10): it decodes in
/// software and compares each picture with the `(PTS, duration)` of its
/// `encoded:true` frames row, in 100 ns, within 1 ms. It only reads the file.
pub(crate) fn verify_segment_decoding(path: &Path, expected: &[(i64, i64)], size: [u32; 2]) -> Result<(), ProbeError> {
    let _apartment = super::com_apartment()?;
    let _runtime = mf::Runtime::initialize()?;
    verify_decoded_frames(path, &mut expected.to_vec(), size, &|| Ok(()), None).map(drop)
}

/// One streaming decoder shared by gate 2 and post-capture repair.
pub(super) struct Decoder {
    reader: IMFSourceReader,
    ended: bool,
    hardware: bool,
}
impl Decoder {
    pub(super) fn open(path: &Path, size: [u32; 2], decoder: Option<&IMFDXGIDeviceManager>) -> Result<Self, ProbeError> {
    let filename = wide(path);
    let reader = mf::mp4_part_reader(PCWSTR(filename.as_ptr()), decoder)?;
    let output = mf::media_type()?;
    stage(unsafe { output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }, "Select video for verification")?;
    stage(unsafe { output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }, "Select NV12 for verification")?;
    stage(unsafe { reader.SetCurrentMediaType(0, None, &output) }, "Configure MP4 decoding")?;
    let media_type = stage(unsafe { reader.GetCurrentMediaType(0) }, "Read the decoded segment format")?;
    let actual = stage(unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }, "Read the decoded segment dimensions")?;
    if actual != mf::pack(size[0], size[1]) {
        return Err(unavailable("The decoded segment dimensions do not match the manifest"));
    }
        Ok(Self { reader, ended: false, hardware: decoder.is_some() })
    }
    pub(super) fn next(&mut self, check: &impl Fn() -> Result<(), ProbeError>) -> Result<Option<(IMFSample, i64)>, ProbeError> {
        loop {
            check()?;
            if self.ended { return Ok(None); }
            let (mut timestamp, mut flags, mut sample) = (0, 0, None);
            stage(unsafe { self.reader.ReadSample(0, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample)) },
                "Read a decoded MP4 frame")?;
            check()?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(unavailable("The decoder reported an error reading the MP4"));
            }
            self.ended = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
            if let Some(sample) = sample {
                if self.hardware || stage(unsafe { sample.GetTotalLength() }, "Check the decoded frame size")? != 0 {
                    return Ok(Some((sample, timestamp)));
                }
            }
        }
    }
}

fn verify_decoded_frames(
    path: &Path, expected: &mut [(i64, i64)], size: [u32; 2],
    check: &impl Fn() -> Result<(), ProbeError>, decoder: Option<&IMFDXGIDeviceManager>,
) -> Result<i64, ProbeError> {
    let mut reader = Decoder::open(path, size, decoder)?;
    let mut decoded = 0;
    let mut previous_pts: Option<i64> = None;
    let mut previous_end = 0;
    loop {
        check()?;
        if let Some((sample, timestamp)) = reader.next(check)? {
                let timing = expected.get_mut(decoded).ok_or_else(|| unavailable("The MP4 contains an unindexed frame"))?;
                let (pts, expected_duration) = *timing;
                let duration = stage(unsafe { sample.GetSampleDuration() }, "Read the MP4 frame duration")?;
                let end = timestamp.checked_add(duration).ok_or_else(|| unavailable("The decoded MP4 duration overflowed"))?;
                if duration <= 0 || previous_pts.is_some_and(|previous| timestamp <= previous)
                    || timestamp.abs_diff(pts) > TIMING_TOLERANCE_100NS
                    || duration.abs_diff(expected_duration) > TIMING_TOLERANCE_100NS
                    || end.abs_diff(pts.saturating_add(expected_duration)) > TIMING_TOLERANCE_100NS
                {
                    return Err(unavailable("The decoded segment timing does not match the frame index"));
                }
                *timing = (timestamp, duration);
                previous_pts = Some(timestamp);
                previous_end = end;
                decoded += 1;
        } else {
            if decoded == expected.len() && decoded != 0 {
                return Ok(previous_end);
            }
            return Err(unavailable("The number of decoded MP4 frames does not match the index"));
        }
    }
}
