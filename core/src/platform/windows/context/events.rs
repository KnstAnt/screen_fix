use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use screen_fix_native_observation::events::{self, StartError};

pub(super) use events::{DISPLAY_CHANGE, Notice, SETTINGS_CHANGE};
pub(in crate::platform::windows) use events::ForegroundInbox;

use super::super::{ProbeError, io_error, unavailable};

/// The recording worker owns this subscription across input/capture teardown.
/// Context owns only a receipt inbox and its separate enrichment subscriptions.
pub(in crate::platform::windows) struct Foreground {
    requests: mpsc::SyncSender<Option<super::super::controller::BufferRequest>>,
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
        endpoint.requests.try_send(Some(super::super::controller::BufferRequest { service, ready, done }))
            .map_err(|_| unavailable("The CPU buffer cannot accept the recording session"))?;
        let _ = wake.set();
        let owner = Self { requests: endpoint.requests.clone(), wake, done: Some(finished) };
        let inbox = match initialized.recv_timeout(screen_fix_native_observation::owner::STARTUP_WAIT) {
            Ok(result) => result.map_err(start_error)?,
            Err(_) => {
                drop(initialized);
                return Err(start_error(StartError::StartupTimeout));
            }
        };
        Ok((owner, inbox, inputs, input))
    }

    pub fn finish(&mut self) -> Result<(), ProbeError> {
        let Some(done) = self.done.take() else { return Ok(()) };
        self.requests.try_send(None).map_err(|_| unavailable("The CPU buffer cannot close foreground delivery"))?;
        let _ = self.wake.set();
        // Final repair needs the history through the last callback.
        done.recv().map_err(|_| unavailable("The CPU buffer exited before closing the foreground subscription"))
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if self.done.is_some() {
            let _ = self.requests.try_send(None);
            let _ = self.wake.set();
        }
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
    fn notice(&self, notice: &mut Notice) { self.0.foreground_notice(notice); }
    fn source_lost(&self, span: screen_fix_native_observation::LossSpan) { self.0.foreground_source_lost(span); }
    fn closed(&self, exit: events::ForegroundExit) { self.0.foreground_closed(exit); }
}
