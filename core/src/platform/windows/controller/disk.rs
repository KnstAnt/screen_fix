use std::{
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    time::{Duration, Instant},
};

use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

use crate::{CaptureError, session::DiskPreflight};

use super::WorkerSession;

const GB: u64 = 1_000_000_000;
/// The free space that starting a recording requires, in GB.
pub(super) const START_MINIMUM_GB: u64 = 20;
pub(super) const START_MINIMUM: u64 = START_MINIMUM_GB * GB;
pub(super) const PAUSE_BELOW: u64 = 5 * GB;
pub(super) const RESUME_ABOVE: u64 = 6 * GB;
const INTERVAL: Duration = Duration::from_secs(1);
pub(super) const MAX_SAMPLE_AGE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub started: Instant,
    pub available_bytes: Option<u64>,
}

/// A newer controller update includes any earlier pause and the result of the last Resume check.
#[derive(Clone, Copy)]
pub(super) struct Reading {
    pub latest: Sample,
    pub last_low: Option<Instant>,
    pub answer: Option<(Instant, Sample)>,
}

impl Reading {
    fn record(&mut self, latest: Sample, received: Instant) {
        // The previous reading must cover the query itself. Associate a gap
        // with this reading at the latest, so it is consumed only once.
        if received.duration_since(self.latest.started) > MAX_SAMPLE_AGE {
            self.last_low = Some((self.latest.started + MAX_SAMPLE_AGE).min(latest.started));
        }
        if latest.available_bytes.is_none_or(|bytes| bytes < PAUSE_BELOW)
            || received.duration_since(latest.started) > MAX_SAMPLE_AGE
        {
            self.last_low = Some(latest.started);
        }
        self.latest = latest;
    }

    pub(super) fn permits_resume(&self, checked: Sample, now: Instant) -> bool {
        now.duration_since(checked.started) <= MAX_SAMPLE_AGE
            && checked.available_bytes.is_some_and(|bytes| bytes > RESUME_ABOVE)
            // A gap before this fresh answer can end at its own start.
            && self.last_low.is_none_or(|at| at <= checked.started)
    }
}

pub(super) struct ResumeRequests(pub concurrent_queue::ConcurrentQueue<Instant>);
impl Default for ResumeRequests {
    fn default() -> Self { Self(concurrent_queue::ConcurrentQueue::bounded(1)) }
}

pub(crate) struct Sampler {
    directory: PathBuf,
    next: Instant,
    reading: Reading,
    pending: Option<Instant>,
}

impl Sampler {
    pub(crate) fn start(session: &WorkerSession) -> Result<(Self, DiskPreflight), CaptureError> {
        // Check the parent of the attempt directories, including any volume
        // mount or junction on the attempts directory itself.
        let directory = session.config().output_root().join("attempts");
        fs::create_dir_all(&directory).map_err(preflight_error)?;
        let started = Instant::now();
        let available_bytes = available(&directory).map_err(preflight_error)?;
        if available_bytes < START_MINIMUM {
            return Err(CaptureError::owned(crate::package::diagnostics::FailureComponent::Controller, "Check recording disk space", None,
                format!("Recording needs at least {START_MINIMUM_GB} GB free. Available: {available_bytes} bytes.")));
        }
        let preflight = DiskPreflight {
            available_bytes, minimum_bytes: START_MINIMUM, duration_reserve_bytes: None,
        };
        let reading = Reading { latest: Sample { started, available_bytes: Some(available_bytes) }, last_low: None, answer: None };
        session.disk_sample(reading);
        Ok((Self { directory, next: started + INTERVAL, reading, pending: None }, preflight))
    }

    pub(in crate::platform::windows) fn service(&mut self, session: &WorkerSession) -> Instant {
        let started = Instant::now();
        if started >= self.next {
            let available_bytes = available(&self.directory).ok();
            let latest = Sample { started, available_bytes };
            if let Ok(request) = session.lifecycle.disk_resume.0.pop() {
                self.pending = Some(request);
            }
            if self.pending.is_some_and(|request| request < started) {
                self.reading.answer = self.pending.take().map(|request| (request, latest));
            }
            self.reading.record(latest, Instant::now());
            session.disk_sample(self.reading);
            self.next = Instant::now() + INTERVAL;
        }
        self.next
    }
}

fn preflight_error(error: io::Error) -> CaptureError {
    CaptureError::owned(crate::package::diagnostics::FailureComponent::Controller, "Check recording disk space", error.raw_os_error(), error.to_string())
}

fn available(directory: &Path) -> io::Result<u64> {
    let mut wide = std::path::absolute(directory)?.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid recording directory"));
    }
    // A trailing separator is required for UNC shares.
    if wide.last() != Some(&u16::from(b'\\')) && wide.last() != Some(&u16::from(b'/')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let mut caller_available = 0;
    // The UTF-16 directory and output buffer live through the call. The other
    // output pointers are optional. Caller-available space accounts for quotas.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut caller_available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(caller_available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_video_and_disk_updates_keep_the_low_after_a_resume_check() {
        use crate::{protocol::MonitorId, session::ReadyVideo};
        use super::super::super::pipeline::channel::channel;
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, mut receive) = channel(Default::default());
        worker.updates = Some(send);
        let video = |monitor, width| ReadyVideo {
            monitor: MonitorId(monitor), physical_size: [width, 1080],
            encoded_size: [width / 2, 540], fps: 30, software: true,
        };
        let request = Instant::now();
        let checked = Sample { started: request + Duration::from_secs(1), available_bytes: Some(RESUME_ABOVE + 1) };
        let mut reading = Reading { latest: checked, last_low: None, answer: Some((request, checked)) };
        worker.video_ready(video(1, 1920));
        worker.disk_sample(reading);
        worker.video_ready(video(2, 2560));
        let low = Sample { started: request + Duration::from_secs(2), available_bytes: Some(PAUSE_BELOW - 1) };
        reading.record(low, low.started);
        worker.disk_sample(reading);
        worker.video_ready(video(1, 1600));
        let high = Sample { started: request + Duration::from_secs(3), available_bytes: Some(START_MINIMUM) };
        reading.record(high, high.started);
        worker.disk_sample(reading);

        let batch = super::super::ControllerUpdates::drain(&mut receive).unwrap();
        assert_eq!(batch.video.len(), 2);
        assert_eq!(batch.video[&MonitorId(1)].1, video(1, 1600));
        assert_eq!(batch.video[&MonitorId(2)].1, video(2, 2560));
        let disk = batch.disk.unwrap();
        assert_eq!(disk.latest.started, high.started);
        assert_eq!(disk.last_low, Some(low.started));
        let (id, answer) = disk.answer.unwrap();
        assert_eq!(id, request);
        assert!(!disk.permits_resume(answer, high.started));
        assert!(receive.try_recv().is_err());
    }

    #[test]
    fn each_owner_retains_its_own_latest_reading() {
        use super::super::CorrectionOwner::{Final, History, Png, Video};
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let publish = |available_bytes| worker.disk_sample(Reading {
            latest: Sample { started: Instant::now(), available_bytes },
            last_low: None, answer: None,
        });
        worker.fixture_repair_ready();
        publish(Some(START_MINIMUM));
        publish(Some(PAUSE_BELOW));
        std::thread::scope(|scope| {
            for owner in [History, Video, Png, Final] {
                let worker = worker.clone();
                scope.spawn(move || {
                    worker.bind_correction_input(owner);
                    let first = worker.correction_input().disk.unwrap();
                    assert_eq!(first.available_bytes, Some(PAUSE_BELOW));
                    assert!(worker.check_media_repair().is_ok());
                    assert_eq!(worker.clone().correction_input().disk.unwrap().started, first.started);
                });
            }
        });
    }

    #[test]
    fn missing_or_expired_measurement_invalidates_repair() {
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.bind_correction_input(super::super::CorrectionOwner::Final);
        worker.fixture_repair_ready();
        worker.begin_repair().unwrap();
        assert!(worker.check_repair().is_ok());
        let publish = |started, available_bytes| worker.disk_sample(Reading {
            latest: Sample { started, available_bytes }, last_low: None, answer: None,
        });
        publish(Instant::now() - MAX_SAMPLE_AGE - Duration::from_secs(1), Some(START_MINIMUM));
        assert!(worker.check_repair().is_err());
        assert!(worker.media_repair_wait_deadline().unwrap() < Instant::now());
        publish(Instant::now(), Some(PAUSE_BELOW));
        assert!(worker.check_repair().is_ok());
        publish(Instant::now(), None);
        assert!(worker.check_repair().is_err());
    }

    #[test]
    fn previous_reading_can_expire_during_a_fresh_query() {
        let start = Instant::now();
        let sample = |seconds| Sample { started: start + Duration::from_secs(seconds), available_bytes: Some(START_MINIMUM) };
        let mut reading = Reading { latest: sample(0), last_low: None, answer: None };
        let checked = sample(2);
        let mut exact = reading;
        exact.record(checked, start + MAX_SAMPLE_AGE);
        assert!(exact.last_low.is_none());
        reading.record(checked, sample(4).started);
        assert_eq!(reading.last_low, Some(checked.started));
        assert!(reading.permits_resume(checked, sample(4).started));
        assert!(!reading.permits_resume(Sample { available_bytes: Some(RESUME_ABOVE), ..checked }, sample(4).started));
        reading.record(Sample { available_bytes: None, ..sample(5) }, sample(5).started);
        assert!(!reading.permits_resume(checked, sample(5).started));
    }
}
