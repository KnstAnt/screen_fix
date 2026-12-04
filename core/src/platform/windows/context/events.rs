use std::sync::Arc;
use screen_fix_native_observation::events::{self, StartError};

pub(super) use events::{DISPLAY_CHANGE, Notice, SETTINGS_CHANGE};
pub(in crate::platform::windows) use events::ForegroundInbox;

use super::super::{ProbeError, io_error, unavailable};

/// The recording worker owns this subscription across input/capture teardown.
/// Context owns only a receipt inbox and its separate enrichment subscriptions.
pub(in crate::platform::windows) struct Foreground(events::ForegroundNotifications);

impl Foreground {
    pub fn start(policy: super::FramePolicy) -> Result<Self, ProbeError> {
        events::ForegroundNotifications::start(Arc::new(ApprovalEvents(policy))).map(Self).map_err(start_error)
    }
    pub fn inbox(&self) -> ForegroundInbox { self.0.inbox() }

    /// Each accepted notice has already reached FramePolicy on the foreground
    /// owner. Join ends that delivery before the final metadata receipt drain.
    pub fn finish(&mut self) -> Result<(), ProbeError> {
        if !self.0.stop_producer() { return Err(unavailable("The foreground notification owner terminated unexpectedly")); }
        let inbox = self.0.inbox();
        let accepted = inbox.drain().len();
        let lost = inbox.take_loss().map_or(0, |span| span.count);
        crate::devlog::devlog!("approval_observer", "action=closed accepted_tail={} lost_tail={}", accepted, lost);
        Ok(())
    }
}

pub(super) struct Notifications {
    enrichment: events::Notifications,
    foreground: ForegroundInbox,
}

impl Notifications {
    pub fn start(foreground: ForegroundInbox) -> Result<Self, ProbeError> {
        events::Notifications::start_enrichment().map(|enrichment| Self { enrichment, foreground }).map_err(start_error)
    }

    pub fn drain(&self) -> impl Iterator<Item = Notice> + '_ {
        self.foreground.drain().into_iter().chain(self.enrichment.drain())
    }

    /// Metadata loss is separate from the direct policy observer delivery.
    pub fn take_loss(&self) -> Option<screen_fix_native_observation::LossSpan> {
        match (self.foreground.take_loss(), self.enrichment.take_loss()) {
            (Some(mut first), Some(second)) => { first.merge(second); Some(first) },
            (first, second) => first.or(second),
        }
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

struct ApprovalEvents(super::FramePolicy);
impl events::ForegroundObserver for ApprovalEvents {
    fn notice(&self, notice: Notice) { self.0.foreground_notice(notice); }
    fn lost(&self) { self.0.foreground_unavailable(); }
    fn source_lost(&self, span: screen_fix_native_observation::LossSpan) { self.0.foreground_source_lost(span); }
    fn closed(&self, _: events::ForegroundExit) { self.0.foreground_closed(); }
}
