//! Capture and video thread lifetime belongs to the session controller.
use super::super::{MonitorId, ProbeError, WorkerSession, video, unavailable, io_error, FailureComponent, report_attempt};
use std::{sync::{Arc, mpsc}, thread};
use screen_fix_native_observation::StaticLease;
use super::super::mp4::handoff;

pub(in crate::platform::windows) type VideoResult = (MonitorId, Result<video::Finished, ProbeError>, EncoderNegotiation);
use crate::package::metadata::EncoderNegotiation;
type VideoWork = Box<dyn FnOnce(&mut EncoderNegotiation, handoff::Sender) -> Result<video::Finished, ProbeError> + Send>;

pub(in crate::platform::windows) struct MediaStart {
    pub reporter: Box<dyn FnOnce() + Send>,
    pub capture: Box<dyn FnOnce() + Send>,
    pub videos: Vec<(MonitorId, VideoWork)>,
    pub result: mpsc::SyncSender<Vec<VideoResult>>,
}

pub(in crate::platform::windows) enum LaunchRequest {
    Package { name: &'static str, component: FailureComponent, run: Box<dyn FnOnce() + Send> },
    Media(MediaStart, handoff::Sender),
    Finalize(super::Milestone),
}

impl MediaStart {
    // No monitor was launched. Complete the result and release the readiness
    // senders before PNG waits for image producers or correction shutdown.
    pub(in crate::platform::windows) fn cancel(self) {
        let _ = self.result.try_send(Vec::new());
    }
}

impl WorkerSession {
    // Retain the unsubmitted launch outside the unwind boundary. No startup
    // observer can interpret a dropped ready sender before we record the fault.
    pub(in crate::platform::windows) fn run_png_owner<T>(&self, start: MediaStart,
        run: impl FnOnce(&mut Option<MediaStart>) -> T, error: impl FnOnce(&T) -> Option<&ProbeError>) -> Option<T> {
        let mut pending = Some(start);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut pending)));
        match &result {
            Ok(output) => {
                if let Some(cause) = error(output) {
                    report_attempt(self, &cause.to_error(FailureComponent::Stills));
                }
            }
            Err(_) => report_attempt(self, &unavailable("The PNG worker terminated unexpectedly").to_error(FailureComponent::Stills)),
        }
        if let Some(start) = pending { start.cancel(); }
        result.ok()
    }

    pub(in crate::platform::windows) fn launch_media(&self, pending: &mut Option<MediaStart>,
        finish: handoff::Sender) -> Result<(), ProbeError> {
        let route = self.launch.as_ref().ok_or_else(|| unavailable("Missing media launch channel"))?;
        let start = pending.take().ok_or_else(|| unavailable("Media startup was already submitted"))?;
        if self.stop_requested() {
            start.cancel();
            return Ok(());
        }
        let failure = match route.try_send(LaunchRequest::Media(start, finish)) {
            Ok(()) => { self.wake(); return Ok(()); }
            Err(mpsc::TrySendError::Full(request)) => (request, "The media launch channel was full"),
            Err(mpsc::TrySendError::Disconnected(request)) => (request, "The controller closed monitor startup"),
        };
        // Preserve the ready senders until the originating fault is reported.
        if let LaunchRequest::Media(start, _) = failure.0 { *pending = Some(start); }
        Err(unavailable(failure.1))
    }

    pub(in crate::platform::windows) fn start_package_owner(&self, name: &'static str, component: FailureComponent,
        run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        #[cfg(test)]
        if self.launch.is_none() {
            thread::Builder::new().name(name.into()).spawn(crate::devlog::inherit(run))?;
            return Ok(());
        }
        let closed = || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "The session controller closed package startup");
        self.launch.as_ref().ok_or_else(closed)?.try_send(LaunchRequest::Package { name, component, run: Box::new(run) })
            .map_err(|_| closed())?;
        self.wake();
        Ok(())
    }
}

pub(super) struct MediaOwners {
    request: mpsc::Receiver<LaunchRequest>,
    support: Vec<thread::JoinHandle<()>>,
    reporter: Option<thread::JoinHandle<()>>,
    capture: Option<thread::JoinHandle<()>>,
    videos: Vec<(MonitorId, thread::JoinHandle<(Result<video::Finished, ProbeError>, EncoderNegotiation)>)>,
    result: Option<mpsc::SyncSender<Vec<VideoResult>>>,
    lease: Arc<StaticLease>,
}

impl MediaOwners {
    pub(super) fn new(request: mpsc::Receiver<LaunchRequest>, lease: Arc<StaticLease>) -> Self {
        Self { request, support: Vec::new(), reporter: None, capture: None, videos: Vec::new(), result: None, lease }
    }

    pub(super) fn service(&mut self, worker: &WorkerSession, journals_open: bool) -> Option<super::Milestone> {
        if self.reporter.as_ref().is_some_and(|thread| thread.is_finished()) {
            if let Some(thread) = self.reporter.take() { let _ = thread.join(); }
        }
        // After journal closure only cleanup can follow. Leave that milestone
        // in the original input until diagnostic outcomes have been posted.
        while journals_open || self.reporter.is_none() {
            let Ok(request) = self.request.try_recv() else { break };
            let (start, finish) = match request {
                LaunchRequest::Package { name, component, run } => {
                    match self.spawn(name.into(), run) {
                        Ok(thread) => self.support.push(thread),
                        Err(error) => report_attempt(worker, &io_error("Start a package owner", error).to_error(component)),
                    }
                    continue;
                }
                LaunchRequest::Media(start, finish) => (start, finish),
                LaunchRequest::Finalize(milestone) => return Some(milestone),
            };
            let MediaStart { reporter, capture, videos, result } = start;
            self.reporter = self.spawn("recording-diagnostic-report".into(), reporter).ok();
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
                let finish = finish.clone();
                match self.spawn(format!("video-monitor-{}", id.0), move || {
                    let _alive = alive;
                    let mut history = EncoderNegotiation::default();
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&mut history, finish)))
                        .unwrap_or_else(|_| Err(unavailable("The monitor video owner terminated unexpectedly")
                            .owned_by(FailureComponent::Video)))
                        .inspect_err(|error| report_attempt(&session, &error.to_error(FailureComponent::Video)));
                    (outcome, history)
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
            || self.videos.iter().any(|(_, handle)| !handle.is_finished()) { return None; }
        let finished = self.videos.drain(..).map(|(id, handle)| {
            let (outcome, history) = handle.join().unwrap_or_else(|_| (
                Err(unavailable("The monitor video owner terminated unexpectedly").owned_by(FailureComponent::Video)),
                EncoderNegotiation::default(),
            ));
            (id, outcome, history)
        }).collect();
        if let Some(result) = self.result.take() { let _ = result.try_send(finished); }
        None
    }

    fn spawn<T: Send + 'static>(&self, name: String,
        run: impl FnOnce() -> T + Send + 'static) -> std::io::Result<thread::JoinHandle<T>> {
        let lease = self.lease.clone();
        thread::Builder::new().name(name).spawn(crate::devlog::inherit(move || {
            // A controller deadline can detach this owner. Keep its lease and
            // result channel until its native resources have actually unwound.
            let _lease = lease;
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("stop", "phase=media_owner_started id={:?} qpc={:?}",
                thread::current().id(), crate::platform::windows::clock::qpc().ok());
            let result = run();
            #[cfg(feature = "dev-log")]
            {
                drop(_lease);
                crate::devlog::devlog!("stop", "phase=media_owner_released id={:?} qpc={:?} start_available={}",
                    thread::current().id(), crate::platform::windows::clock::qpc().ok(), !super::RECORDING_OWNED.load(std::sync::atomic::Ordering::Acquire));
            }
            result
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::AtomicBool, time::{Duration, Instant}};

    #[test]
    fn package_start_returns_before_controller_service() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, receive) = mpsc::sync_channel(1);
        worker.launch = Some(send);
        let (result, observed) = mpsc::sync_channel(1);
        worker.start_package_owner("test-package", FailureComponent::Journal, move || { result.try_send(7).unwrap(); }).unwrap();
        assert!(matches!(observed.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let LaunchRequest::Package { run, .. } = receive.try_recv().unwrap() else { panic!("missing package work") };
        run();
        assert_eq!(observed.try_recv().unwrap(), 7);
    }

    #[test]
    fn finishing_capture_posts_only_the_milestone_before_controller_service() {
        use super::super::Milestone;
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, receive) = mpsc::sync_channel(1);
        worker.launch = Some(send);
        worker.milestone(Milestone::CaptureEnded).unwrap();
        assert!(matches!(receive.try_recv(), Ok(LaunchRequest::Finalize(Milestone::CaptureEnded))));
        worker.milestone(Milestone::CleanupFinished).unwrap();
        assert!(matches!(receive.try_recv(), Ok(LaunchRequest::Finalize(Milestone::CleanupFinished))));
        assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn stopped_controller_can_release_a_delayed_owner_without_releasing_the_attempt() {
        static CLAIM: AtomicBool = AtomicBool::new(false);
        let (send, receive) = mpsc::sync_channel(1);
        let worker = WorkerSession::still_fixture(std::env::temp_dir());
        let mut owners = MediaOwners::new(receive, Arc::new(StaticLease::claim(&CLAIM).unwrap()));
        let (release, blocked) = mpsc::sync_channel(1);
        let (entered, active) = mpsc::sync_channel(1);
        send.send(LaunchRequest::Package { name: "test-delayed-owner", component: FailureComponent::Journal, run: Box::new(move || {
            entered.send(Instant::now()).unwrap();
            blocked.recv().unwrap();
            entered.send(Instant::now()).unwrap();
        }) }).ok().unwrap();
        let _ = owners.service(&worker, true);
        active.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        worker.request_stop();
        let _ = owners.service(&worker, true);
        drop(owners);
        let returned = Instant::now();
        let held = StaticLease::claim(&CLAIM).is_none();
        println!("PERF_STOP delayed_owner held={held}");
        assert!(held);
        release.send(()).unwrap();
        let owner_exit = active.recv_timeout(Duration::from_secs(5)).unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        while StaticLease::claim(&CLAIM).is_none() {
            assert!(Instant::now() < limit);
            thread::yield_now();
        }
        let reacquired = Instant::now();
        assert!(returned <= owner_exit && owner_exit <= reacquired);
        println!("PERF_STOP delayed_owner reacquired=true");
        println!("PERF_STOP delayed_times detach_us={} owner_body_end_us={} claim_us={}",
            returned.duration_since(start).as_micros(), owner_exit.duration_since(start).as_micros(),
            reacquired.duration_since(start).as_micros());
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
            (Err(unavailable("fixture video result")), EncoderNegotiation::default())
        })));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.stop_requested() {
            let _ = owners.service(&worker, true);
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(matches!(completed.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release.send(()).unwrap();
        loop {
            let _ = owners.service(&worker, true);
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
            let start = MediaStart { reporter: Box::new(|| {}), result,
                capture: Box::new(move || blocked.recv().unwrap()),
                videos: vec![(MonitorId(1), Box::new(move |history, _finish| {
                    history.omitted = 3;
                    if panic { panic!("fixture video panic"); }
                    Err(unavailable("fixture preflight error"))
                }))] };
            let (finish, _png) = handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
            send.send(LaunchRequest::Media(start, finish)).ok().unwrap();
            let _ = owners.service(&worker, true);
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
                let _ = owners.service(&worker, true);
                if let Ok(outcomes) = completed.try_recv() {
                    assert_eq!(outcomes.len(), 1);
                    assert_eq!(outcomes[0].0, MonitorId(1));
                    assert_eq!(outcomes[0].2.omitted, 3);
                    let error = outcomes[0].1.as_ref().err().unwrap();
                    assert_eq!(error.stage, expected);
                    break;
                }
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
        }
    }

    fn prepared() -> (MediaStart, mpsc::Receiver<Vec<VideoResult>>, mpsc::Receiver<()>) {
        let (result, completed) = mpsc::sync_channel(1);
        let (ready, admitted) = mpsc::sync_channel(1);
        (MediaStart { reporter: Box::new(|| {}), result,
            capture: Box::new(move || { ready.send(()).unwrap(); }), videos: Vec::new() }, completed, admitted)
    }

    #[test]
    fn png_submits_media_only_after_entering_mta() {
        for monitors in [1, 2] {
            let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
            let (send, receive) = mpsc::sync_channel(3);
            worker.launch = Some(send);
            for name in ["journals", "live-media-repair"] {
                worker.start_package_owner(name, FailureComponent::Journal, || {}).unwrap();
            }
            let (mut start, completed, admitted) = prepared();
            for id in 1..=monitors {
                start.videos.push((MonitorId(id), Box::new(|_, _| panic!("unexpected Video call"))));
            }
            let (permit, gate) = mpsc::channel();
            let (signal, entered) = mpsc::channel();
            let session = worker.clone();
            worker.start_package_owner("native-png", FailureComponent::Stills, move || {
                signal.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(10)).unwrap();
                let (finish, queue) = handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
                let mut pending = Some(start);
                session.launch_media(&mut pending, finish).unwrap_or_else(|e| panic!("{e}"));
                assert!(pending.is_none());
                gate.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(queue.is_drained());
            }).unwrap();
            for expected in ["journals", "live-media-repair"] {
                let LaunchRequest::Package { name, run, .. } = receive.try_recv().unwrap() else { panic!("missing package") };
                assert_eq!(name, expected);
                run();
            }
            let LaunchRequest::Package { name: "native-png", run, .. } = receive.try_recv().unwrap() else { panic!("missing PNG") };
            let png = thread::spawn(run);
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert!(matches!(admitted.try_recv(), Err(mpsc::TryRecvError::Empty)));
            permit.send(()).unwrap();
            let LaunchRequest::Media(start, route) = receive.recv_timeout(Duration::from_secs(10)).unwrap()
                else { panic!("missing Media") };
            assert!(start.videos.iter().map(|(id, _)| id.0).eq(1..=monitors));
            drop(route);
            start.cancel();
            permit.send(()).unwrap();
            png.join().unwrap();
            assert!(completed.try_recv().unwrap().is_empty());
            assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
    }

    #[test]
    fn png_unwind_after_submission_leaves_cancellation_to_controller() {
        static CLAIM: AtomicBool = AtomicBool::new(false);
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, receive) = mpsc::sync_channel(1);
        worker.launch = Some(send);
        let mut owners = MediaOwners::new(receive, Arc::new(StaticLease::claim(&CLAIM).unwrap()));
        let (start, completed, admitted) = prepared();
        let result: Option<()> = worker.run_png_owner(start, |pending| {
            let (finish, _queue) = handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
            worker.launch_media(pending, finish).unwrap_or_else(|e| panic!("{e}"));
            panic!("fixture failure after submission");
        }, |_| None);
        assert!(result.is_none() && worker.attempt_failed() && worker.stop_requested());
        assert!(matches!(completed.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let _ = owners.service(&worker, true);
        assert!(completed.try_recv().unwrap().is_empty());
        assert!(matches!(admitted.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        if let Some(reporter) = owners.reporter.take() { reporter.join().unwrap(); }
    }

    #[test]
    fn png_failure_or_unwind_before_launch_finishes_monitor_startup() {
        for panic in [false, true] {
            let worker = WorkerSession::still_fixture(std::env::temp_dir());
            let (start, completed, admitted) = prepared();
            let result = worker.run_png_owner(start, |_| {
                if panic { panic!("fixture PNG failure"); }
                unavailable("fixture PNG initialization")
            }, |error| Some(error));
            assert_eq!(result.is_none(), panic);
            assert!(worker.attempt_failed() && worker.stop_requested());
            assert!(completed.try_recv().unwrap().is_empty());
            assert!(matches!(admitted.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        }
    }

    #[test]
    fn stop_before_png_handoff_releases_startup_without_media() {
        let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
        let (send, receive) = mpsc::sync_channel(1);
        worker.launch = Some(send);
        let (start, completed, admitted) = prepared();
        let mut pending = Some(start);
        let (finish, queue) = handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
        worker.request_stop();
        worker.launch_media(&mut pending, finish).unwrap_or_else(|e| panic!("{e}"));
        assert!(pending.is_none() && queue.is_drained());
        assert!(completed.try_recv().unwrap().is_empty());
        assert!(matches!(admitted.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(!worker.attempt_failed());
    }

    #[test]
    fn failed_png_handoff_keeps_readiness_until_fault_and_releases_the_writer_route() {
        for full in [false, true] {
            let mut worker = WorkerSession::still_fixture(std::env::temp_dir());
            let (send, receive) = mpsc::sync_channel(1);
            let _keep = if full {
                send.send(LaunchRequest::Finalize(super::super::Milestone::CaptureEnded)).ok().unwrap();
                Some(receive)
            } else { drop(receive); None };
            worker.launch = Some(send);
            let (start, completed, admitted) = prepared();
            let mut pending = Some(start);
            let (finish, queue) = handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
            let error = worker.launch_media(&mut pending, finish).unwrap_err();
            assert!(queue.is_drained());
            assert!(matches!(admitted.try_recv(), Err(mpsc::TryRecvError::Empty)));
            report_attempt(&worker, &error.to_error(FailureComponent::Stills));
            pending.take().unwrap().cancel();
            assert!(worker.attempt_failed() && worker.stop_requested());
            assert!(completed.try_recv().unwrap().is_empty());
            assert!(matches!(admitted.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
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
        let (release, blocked) = mpsc::channel();
        let start = MediaStart { reporter: Box::new(move || { let _ = blocked.recv(); }), result,
            capture: Box::new(move || { called.send(()).unwrap(); }),
            videos: vec![(MonitorId(1), Box::new(move |_, _finish| { video.send(()).unwrap(); Err(unavailable("unexpected launch")) }))] };
        let (finish, _png) = handoff::open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
        send.send(LaunchRequest::Media(start, finish)).ok().unwrap();
        let _ = owners.service(&worker, true);
        assert!(completed.try_recv().unwrap().is_empty());
        use super::super::Milestone;
        send.send(LaunchRequest::Finalize(Milestone::CaptureEnded)).ok().unwrap();
        assert!(matches!(owners.service(&worker, true), Some(Milestone::CaptureEnded)));
        send.send(LaunchRequest::Finalize(Milestone::CleanupFinished)).ok().unwrap();
        assert!(owners.service(&worker, false).is_none());
        release.send(()).unwrap();
        owners.reporter.take().unwrap().join().unwrap();
        assert!(matches!(owners.service(&worker, false), Some(Milestone::CleanupFinished)));
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    }
}
