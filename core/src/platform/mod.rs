use std::path::Path;

use crate::{CaptureError, config::{DisplayKey, ResolvedCaptureConfig}, session::SessionHandle};

pub(crate) mod windows;

pub use screen_fix_elevated::restrict_dll_search as restrict_release_dll_search;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct WindowsEvidence {
    pub product: String,
    pub product_type: u8,
    pub build: u32,
    pub update_revision: Option<u32>,
    pub edition_id: Option<String>,
    pub version: Option<String>,
    pub architecture: String,
    pub security: SecuritySupport,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SecuritySupport {
    Eligible,
    Ended,
    EsuUnknown,
    Unknown,
}

#[derive(Clone)]
pub struct Display {
    pub key: DisplayKey,
    pub label: String,
}

pub fn displays() -> Result<Vec<Display>, CaptureError> {
    windows::displays().map_err(|error| error.to_error(crate::package::diagnostics::FailureComponent::Capture))
}

pub struct ApprovedWindows {
    pub monitors: Vec<DisplayKey>,
    pub evidence_incomplete: bool,
    /// Launcher children with a visible window, for approved executables
    /// that have none.
    pub launcher_children: Vec<LauncherChild>,
}

/// A process that an approved executable started from its own directory
/// tree. It is never approved by this relation; the Recorder only offers to
/// approve `child` in place of `launcher`. Neither path may be logged (A7.5).
#[derive(Clone, PartialEq, Eq)]
pub struct LauncherChild {
    /// The approved executable that started the child.
    pub launcher: crate::config::ExecutableIdentity,
    /// The child's canonical executable identity.
    pub child: crate::config::ExecutableIdentity,
}

impl LauncherChild {
    /// The child's executable file name, for the Recorder's wording.
    pub fn child_name(&self) -> &str {
        file_name(&self.child)
    }

    /// The launcher's executable file name, for the Recorder's wording.
    pub fn launcher_name(&self) -> &str {
        file_name(&self.launcher)
    }
}

fn file_name(identity: &crate::config::ExecutableIdentity) -> &str {
    Path::new(identity.executable()).file_name().and_then(|name| name.to_str()).unwrap_or(identity.executable())
}

impl std::fmt::Debug for LauncherChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Paths stay out of any formatted status (A7.5).
        f.write_str("LauncherChild { .. }")
    }
}

pub fn resolve_executable(path: &Path) -> Result<crate::config::ExecutableIdentity, CaptureError> {
    windows::preflight::resolve_executable(path)
}

pub fn approved_windows(approved: &[crate::config::ExecutableIdentity]) -> Result<ApprovedWindows, CaptureError> {
    windows::preflight::approved_windows(approved)
}

pub use windows::ui_window::RecorderWindow;

pub fn attach_recorder_window(id: crate::protocol::WindowId) -> Result<RecorderWindow, CaptureError> {
    RecorderWindow::attach(id)
}

pub use windows::hotkeys::RecorderHotkeys;

pub fn start_recording_with_hotkeys(
    config: ResolvedCaptureConfig,
    hotkeys: &mut RecorderHotkeys,
    trigger: Option<crate::session::hotkey::HotkeyActivation>,
) -> Result<SessionHandle, CaptureError> {
    use crate::platform::windows::controller;

    if !config.calibrations().is_empty() {
        return Err(CaptureError::unsupported_configuration(
            "The selected capture configuration requires the M1 recording backend."
        ));
    }
    if !hotkeys.available() {
        return Err(CaptureError::owned(crate::package::diagnostics::FailureComponent::Controller, "Register recorder hotkeys", None, "The recorder hotkey owner is unavailable.".into()));
    }
    controller::spawn(config, hotkeys.claim()?, trigger)
}
