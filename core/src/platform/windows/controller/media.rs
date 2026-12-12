//! Capture and video thread lifetime belongs to the session controller.
use super::super::{MonitorId, ProbeError, WorkerSession, video, unavailable, io_error, FailureComponent, report_attempt};
use std::{sync::{Arc, mpsc}, thread};
use screen_fix_native_observation::StaticLease;

pub(in crate::platform::windows) type VideoResult = (MonitorId, Result<video::Finished, ProbeError>);
type VideoWork = Box<dyn FnOnce() -> Result<video::Finished, ProbeError> + Send>;

pub(in crate::platform::windows) struct MediaStart {
    pub png: Box<dyn FnOnce() + Send>,
    pub reporter: Box<dyn FnOnce() + Send>,
    pub capture: Box<dyn FnOnce() + Send>,
    pub videos: Vec<(MonitorId, VideoWork)>,
    pub result: mpsc::SyncSender<Vec<VideoResult>>,
}

pub(in crate::platform::windows) enum LaunchRequest {
    Package { name: &'static str, run: Box<dyn FnOnce() + Send>, started: mpsc::SyncSender<std::io::Result<()>> },
    Media(MediaStart),
}

impl WorkerSession {
    pub(in crate::platform::windows) fn start_package_owner(&self, name: &'static str,
        run: impl FnOnce() + Send + 'static) -> std::io::Result<mpsc::Receiver<()>> {
        let (exit, finished) = mpsc::sync_channel(1);
        let work = move || { run(); let _ = exit.try_send(()); };
        #[cfg(test)]
        if self.launch.is_none() {
            thread::Builder::new().name(name.into()).spawn(crate::devlog::inherit(work))?;
            return Ok(finished);
        }
        let closed = || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "The session controller closed package startup");
        let (started, accepted) = mpsc::sync_channel(1);
        self.launch.as_ref().ok_or_else(closed)?.send(LaunchRequest::Package { name, run: Box::new(work), started })
            .map_err(|_| closed())?;
        self.wake();
        accepted.recv().map_err(|_| closed())??;
        Ok(finished)
    }
}

pub(super) struct MediaOwners {
    request: mpsc::Receiver<LaunchRequest>,
    support: Vec<thread::JoinHandle<()>>,
    capture: Option<thread::JoinHandle<()>>,
    videos: Vec<(MonitorId, thread::JoinHandle<Result<video::Finished, ProbeError>>)>,
    result: Option<mpsc::SyncSender<Vec<VideoResult>>>,
    lease: Arc<StaticLease>,
}

impl MediaOwners {
    pub(super) fn new(request: mpsc::Receiver<LaunchRequest>, lease: Arc<StaticLease>) -> Self {
        Self { request, support: Vec::new(), capture: None, videos: Vec::new(), result: None, lease }
    }

    pub(super) fn service(&mut self, worker: &WorkerSession) {
        let request = self.request.try_recv();
        if let Ok(LaunchRequest::Package { name, run, started }) = request {
            let launched = self.spawn(name.into(), run).map(|thread| self.support.push(thread));
            let _ = started.try_send(launched);
        } else if let Ok(LaunchRequest::Media(start)) = request {
            let MediaStart { png, reporter, capture, videos, result } = start;
            match self.spawn("native-png".into(), png) {
                Ok(thread) => self.support.push(thread),
                Err(error) => report_attempt(worker, &io_error("Start the native PNG worker", error).to_error(FailureComponent::Stills)),
            }
            if let Ok(thread) = self.spawn("recording-diagnostic-report".into(), reporter) {
                self.support.push(thread);
            }
            if !worker.stop_requested() {
                let alive = result.clone();
                match self.spawn("capture".into(), move || { let _alive = alive; capture() }) {
                    Ok(thread) => self.capture = Some(thread),
                    Err(error) => report_attempt(worker, &io_error("Start the shared capture owner", error).to_error(FailureComponent::Capture)),
                }
            }
            for (id, work) in videos {
                if worker.stop_requested() { break; }
                let alive = result.clone();
                let session = worker.clone();
                match self.spawn(format!("video-monitor-{}", id.0), move || {
                    let _alive = alive;
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                        .unwrap_or_else(|_| Err(unavailable("The monitor video owner terminated unexpectedly")
                            .owned_by(FailureComponent::Video)))
                        .inspect_err(|error| report_attempt(&session, &error.to_error(FailureComponent::Video)))
                }) {
                    Ok(thread) => self.videos.push((id, thread)),
                    Err(error) => {
                        report_attempt(worker, &io_error("Start the monitor video owner", error).to_error(FailureComponent::Video));
                        break;
                    }
                }
            }
            self.result = Some(result);
        }
        let mut i = 0;
        while i < self.support.len() {
            if self.support[i].is_finished() { let _ = self.support.swap_remove(i).join(); } else { i += 1; }
        }
        if self.capture.as_ref().is_some_and(|handle| handle.is_finished())
            && self.capture.take().is_some_and(|handle| handle.join().is_err()) {
            report_attempt(worker, &unavailable("The capture owner terminated unexpectedly").to_error(FailureComponent::Capture));
        }
        if self.result.is_none() || self.capture.is_some()
            || self.videos.iter().any(|(_, handle)| !handle.is_finished()) { return; }
        let finished = self.videos.drain(..).map(|(id, handle)| {
            let outcome = handle.join().unwrap_or_else(|_| Err(unavailable("The monitor video owner terminated unexpectedly")
                .owned_by(FailureComponent::Video)));
            (id, outcome)
        }).collect();
        if let Some(result) = self.result.take() { let _ = result.try_send(finished); }
    }

    fn spawn<T: Send + 'static>(&self, name: String,
        run: impl FnOnce() -> T + Send + 'static) -> std::io::Result<thread::JoinHandle<T>> {
        let lease = self.lease.clone();
        thread::Builder::new().name(name).spawn(crate::devlog::inherit(move || {
            // A controller deadline can detach this owner. Keep its lease and
            // result channel until its native resources have actually unwound.
            let _lease = lease;
            run()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::AtomicBool, time::{Duration, Instant}};

    #[test]
    fn stopped_controller_can_release_a_delayed_owner_without_releasing_the_attempt() {
        static CLAIM: AtomicBool = AtomicBool::new(false);
        let (send, receive) = mpsc::sync_channel(1);
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let mut owners = MediaOwners::new(receive, Arc::new(StaticLease::claim(&CLAIM).unwrap()));
        let (release, blocked) = mpsc::sync_channel(1);
        let (entered, active) = mpsc::sync_channel(1);
        let (startup, started) = mpsc::sync_channel(1);
        send.send(LaunchRequest::Package { name: "test-delayed-owner", started: startup, run: Box::new(move || {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
        }) }).ok().unwrap();
        owners.service(&worker);
        started.try_recv().unwrap().unwrap();
        active.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.request_stop();
        owners.service(&worker);
        drop(owners);
        assert!(StaticLease::claim(&CLAIM).is_none());
        release.send(()).unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        while StaticLease::claim(&CLAIM).is_none() {
            assert!(Instant::now() < limit);
            thread::yield_now();
        }
    }

    #[test]
    fn capture_panic_is_reported_while_video_is_still_running() {
        static CLAIM: AtomicBool = AtomicBool::new(false);
        let (_send, receive) = mpsc::sync_channel(1);
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let mut owners = MediaOwners::new(receive, Arc::new(StaticLease::claim(&CLAIM).unwrap()));
        let (release, blocked) = mpsc::channel();
        let (result, completed) = mpsc::sync_channel(1);
        owners.result = Some(result);
        owners.capture = Some(thread::spawn(|| panic!("capture failure")));
        owners.videos.push((MonitorId(1), thread::spawn(move || {
            blocked.recv().unwrap();
            Err(unavailable("fixture video result"))
        })));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.stop_requested() {
            owners.service(&worker);
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(matches!(completed.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release.send(()).unwrap();
        loop {
            owners.service(&worker);
            if let Ok(outcomes) = completed.try_recv() {
                assert_eq!(outcomes.len(), 1);
                assert_eq!(outcomes[0].0, MonitorId(1));
                break;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
    }

    #[test]
    fn video_exit_reports_the_cause_before_capture_finishes() {
        static CLAIMS: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
        for (claim, panic) in CLAIMS.iter().zip([false, true]) {
            let (send, receive) = mpsc::sync_channel(1);
            let worker = WorkerSession::still_fixture(std::env::temp_dir());
            let mut owners = MediaOwners::new(receive, Arc::new(StaticLease::claim(claim).unwrap()));
            let (release, blocked) = mpsc::channel();
            let (result, completed) = mpsc::sync_channel(1);
            let start = MediaStart { png: Box::new(|| {}), reporter: Box::new(|| {}), result,
                capture: Box::new(move || blocked.recv().unwrap()),
                videos: vec![(MonitorId(1), Box::new(move || {
                    if panic { panic!("fixture video panic"); }
                    Err(unavailable("fixture preflight error"))
                }))] };
            send.send(LaunchRequest::Media(start)).ok().unwrap();
            owners.service(&worker);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.stop_requested() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let expected = if panic { "The monitor video owner terminated unexpectedly" } else { "fixture preflight error" };
            assert_eq!(worker.fault_outcome().error.unwrap().operation(), expected);
            assert!(matches!(completed.try_recv(), Err(mpsc::TryRecvError::Empty)));
            release.send(()).unwrap();
            loop {
                owners.service(&worker);
                if let Ok(outcomes) = completed.try_recv() {
                    assert_eq!(outcomes.len(), 1);
                    assert_eq!(outcomes[0].0, MonitorId(1));
                    let error = outcomes[0].1.as_ref().err().unwrap();
                    assert_eq!(error.stage, expected);
                    break;
                }
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
        }
    }

    #[test]
    fn stop_before_media_launch_returns_no_monitor_results() {
        static CLAIM: AtomicBool = AtomicBool::new(false);
        let (send, receive) = mpsc::sync_channel(1);
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        worker.request_stop();
        let mut owners = MediaOwners::new(receive, Arc::new(StaticLease::claim(&CLAIM).unwrap()));
        let (result, completed) = mpsc::sync_channel(1);
        let (called, started) = mpsc::channel();
        let video = called.clone();
        let start = MediaStart { png: Box::new(|| {}), reporter: Box::new(|| {}), result,
            capture: Box::new(move || { called.send(()).unwrap(); }),
            videos: vec![(MonitorId(1), Box::new(move || { video.send(()).unwrap(); Err(unavailable("unexpected launch")) }))] };
        send.send(LaunchRequest::Media(start)).ok().unwrap();
        owners.service(&worker);
        assert!(completed.try_recv().unwrap().is_empty());
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    }
}
