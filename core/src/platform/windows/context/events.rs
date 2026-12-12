use std::collections::VecDeque;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc};
use screen_fix_native_observation::events::{self, StartError};

pub(super) use events::{DISPLAY_CHANGE, Notice, SETTINGS_CHANGE};
/// Context returns its receiving end even when initialization or input processing fails.
pub(in crate::platform::windows) struct ForegroundInbox {
    input: Option<events::ForegroundInbox>,
    returned: mpsc::SyncSender<events::ForegroundInbox>,
}

impl Drop for ForegroundInbox {
    fn drop(&mut self) {
        if let Some(input) = self.input.take() { let _ = self.returned.try_send(input); }
    }
}

impl std::ops::Deref for ForegroundInbox {
    type Target = events::ForegroundInbox;
    fn deref(&self) -> &Self::Target { self.input.as_ref().expect("active foreground inbox") }
}

use super::super::{ProbeError, io_error, unavailable};

/// The recording worker owns this subscription across input/capture teardown.
/// Context owns only a receipt inbox and its separate enrichment subscriptions.
pub(in crate::platform::windows) struct Foreground {
    returned: mpsc::Receiver<events::ForegroundInbox>,
    stop: Arc<AtomicBool>,
    wake: Arc<screen_fix_native_observation::wake::WakeEvent>,
    done: Option<mpsc::Receiver<()>>,
}

impl Foreground {
    pub fn start(policy: super::FramePolicy, worker: &super::super::controller::WorkerSession, topology: super::super::display::topology::SurveyOwner) -> Result<(Self, ForegroundInbox, super::super::readback::BufferInputs, super::super::pipeline::channel::Sender<super::super::input::Session>), ProbeError> {
        let endpoint = worker.buffer_endpoint()?;
        let wake = endpoint.wake.clone();
        let (inputs, input, buffer_service) = super::super::readback::buffer_service(worker.clone(), worker.config().monitors().len(), worker.pipeline_notify(), wake.clone())?;
        let worker = worker.clone();
        let service: events::BufferService = Box::new(move || {
            let policy = std::rc::Rc::new(policy);
            let mut step = buffer_service(policy.clone());
            let mut next = std::time::Instant::now();
            let service: events::BufferStep = Box::new(move || {
                let input_deadline = step().map(|delay| std::time::Instant::now() + delay);
                let display = worker.refresh_displays(&topology, &mut next);
                let input = input_deadline.map(|at| at.saturating_duration_since(std::time::Instant::now()));
                input.into_iter().chain(display).min()
            });
            (Arc::new(ApprovalEvents(policy)), service)
        });
        let (ready, initialized) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        endpoint.requests.try_send(super::super::controller::BufferRequest {
            service, ready, stop: stop.clone(), done,
        }).map_err(|_| unavailable("The CPU buffer cannot accept the recording session"))?;
        let _ = wake.set();
        let inbox = match initialized.recv_timeout(screen_fix_native_observation::owner::STARTUP_WAIT) {
            Ok(result) => result.map_err(start_error)?,
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = wake.set();
                return Err(start_error(StartError::StartupTimeout));
            }
        };
        let (give_back, returned) = mpsc::sync_channel(1);
        Ok((Self { returned, stop, wake, done: Some(finished) },
            ForegroundInbox { input: Some(inbox), returned: give_back }, inputs, input))
    }

    pub fn finish(&mut self) -> Result<(), ProbeError> {
        if self.done.is_none() { return Ok(()); }
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.set();
        if self.done.as_ref().is_some_and(|done| done.recv().is_err()) {
            return Err(unavailable("The CPU buffer exited before closing the foreground subscription"));
        }
        let inbox = self.returned.try_recv().map_err(|_| unavailable("Foreground receiver did not return after buffer shutdown"))?;
        self.done = None;
        let accepted = inbox.drain().len();
        let lost = inbox.take_loss().map_or(0, |span| span.count);
        crate::devlog::devlog!("approval_observer", "action=closed accepted_tail={} lost_tail={}", accepted, lost);
        Ok(())
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.set();
    }
}

pub(super) struct Notifications {
    pub(super) resumed: VecDeque<Notice>,
    pub(super) enrichment: events::BufferContext,
    foreground: ForegroundInbox,
}

impl Notifications {
    pub fn start(foreground: ForegroundInbox) -> Result<Self, ProbeError> {
        events::BufferContext::open().map(|enrichment| Self { enrichment, foreground, resumed: VecDeque::new() }).map_err(start_error)
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Notice> + '_ {
        self.resumed.drain(..).chain(self.foreground.drain()).chain(self.enrichment.drain())
    }

    /// Metadata loss is separate from the direct policy observer delivery.
    pub fn take_loss(&mut self) -> Option<screen_fix_native_observation::LossSpan> {
        self.take_losses().into_iter().flatten().reduce(|mut first, second| { first.merge(second); first })
    }

    pub fn take_losses(&mut self) -> [Option<screen_fix_native_observation::LossSpan>; 2] {
        [self.foreground.take_loss(), self.enrichment.take_loss()]
    }

    pub fn running(&self) -> bool { self.enrichment.running() && self.foreground.running() }
}

fn start_error(error: StartError) -> ProbeError {
    match error {
        StartError::Spawn(error) => io_error("Start context notification loop", error),
        StartError::StartupTimeout => unavailable("A context notification loop did not start"),
        StartError::HookRegistration => unavailable("Could not subscribe to Windows context notifications"),
        StartError::HiddenWindowModule => unavailable("Could not get the window context module"),
        StartError::HiddenWindowClass => unavailable("Could not register the window context class"),
        StartError::HiddenWindowCreation => unavailable("Could not create the hidden top-level context window"),
    }
}

struct ApprovalEvents(std::rc::Rc<super::FramePolicy>);
impl events::ForegroundObserver for ApprovalEvents {
    fn notice(&self, notice: Notice) { self.0.foreground_notice(notice); }
    fn source_lost(&self, span: screen_fix_native_observation::LossSpan) { self.0.foreground_source_lost(span); }
    fn closed(&self, exit: events::ForegroundExit) { self.0.foreground_closed(exit); }
}
