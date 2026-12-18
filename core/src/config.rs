use std::{collections::BTreeMap, fmt, num::NonZeroU16, path::{Path, PathBuf}};

use crate::{
    protocol::{
        BoundedList, BoundedText, DeviceId, Evidence, MonitorId, UnavailableReason, UncertaintyUs,
        ipc::elevated::runtime::{MAX_APPROVAL_KEY_BYTES, MAX_APPROVED_EXECUTABLES},
    },
    util::has_duplicate,
};

pub const MAX_SELECTED_MONITORS: usize = 32;
const MAX_CALIBRATED_DEVICES: usize = 128;

/// A stable display-selection key. Windows supplies the physical monitor device path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DisplayKey(Box<str>);

impl DisplayKey {
    pub fn new(value: &str) -> Result<Self, ConfigError> {
        if value.is_empty() || value.len() > 512 || value.contains('\0') {
            return Err(ConfigError::InvalidDisplayKey);
        }
        Ok(Self(value.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    Disabled,
    OptIn,
}

/// Lossless compression for still screenshots in one recording attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PngCompression {
    #[default]
    Fast,
    Fastest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapturePace {
    #[default]
    Fps30,
    Fps60,
}

impl CapturePace {
    pub fn frames_per_second(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableIdentity(BoundedText<MAX_APPROVAL_KEY_BYTES>);

impl ExecutableIdentity {
    /// Takes the executable identity already resolved by the platform/profile provider.
    pub fn new(resolved_executable: &str) -> Result<Self, ConfigError> {
        if resolved_executable.trim().is_empty() || resolved_executable.contains('\0') {
            return Err(ConfigError::InvalidExecutableIdentity);
        }
        BoundedText::new(resolved_executable)
            .map(Self)
            .map_err(|_| ConfigError::InvalidExecutableIdentity)
    }

    pub fn executable(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedProfile {
    revision: NonZeroU16,
    approved: BoundedList<ExecutableIdentity, MAX_APPROVED_EXECUTABLES>,
    clipboard: ClipboardMode,
    capture_pace: CapturePace,
    png_compression: PngCompression,
    pen_hid: bool,
}

impl ResolvedProfile {
    /// M1 supplies explicit identities through the same resolved value consumed by capture.
    /// An empty selection grants no application approval.
    pub fn m1_stub(
        revision: NonZeroU16,
        approved: Vec<ExecutableIdentity>,
        clipboard: ClipboardMode,
        capture_pace: CapturePace,
    ) -> Result<Self, ConfigError> {
        let approved = BoundedList::new(approved).map_err(|_| ConfigError::TooManyApprovedIdentities)?;
        if has_duplicate(approved.as_slice(), |previous, identity| previous == identity) {
            return Err(ConfigError::DuplicateApprovedIdentity);
        }
        Ok(Self { revision, approved, clipboard, capture_pace, png_compression: PngCompression::default(), pen_hid: false })
    }

    pub fn with_png_compression(mut self, compression: PngCompression) -> Self {
        self.png_compression = compression;
        self
    }

    pub fn png_compression(&self) -> PngCompression {
        self.png_compression
    }

    pub fn with_pen_hid(mut self, enabled: bool) -> Self {
        self.pen_hid = enabled;
        self
    }

    pub fn pen_hid(&self) -> bool {
        self.pen_hid
    }

    pub fn revision(&self) -> NonZeroU16 {
        self.revision
    }

    pub fn approved_identities(&self) -> &[ExecutableIdentity] {
        self.approved.as_slice()
    }

    pub fn clipboard(&self) -> ClipboardMode {
        self.clipboard
    }

    pub fn capture_pace(&self) -> CapturePace {
        self.capture_pace
    }
}

/// Statistical p99.9 delay correction, with the source calibration revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeviceCalibration {
    pub device: DeviceId,
    pub receipt_delay_p999_us: UncertaintyUs,
    pub calibration_revision: NonZeroU16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedMonitor {
    pub id: MonitorId,
    pub key: DisplayKey,
}

#[derive(Debug, Clone)]
pub struct ResolvedCaptureConfig {
    output_root: PathBuf,
    monitors: BoundedList<SelectedMonitor, MAX_SELECTED_MONITORS>,
    pub(crate) display_ids: BTreeMap<DisplayKey, MonitorId>,
    profile: ResolvedProfile,
    calibrations: BoundedList<DeviceCalibration, MAX_CALIBRATED_DEVICES>,
}

impl ResolvedCaptureConfig {
    pub fn new(
        output_root: PathBuf,
        monitors: Vec<SelectedMonitor>,
        profile: ResolvedProfile,
        calibrations: Vec<DeviceCalibration>,
    ) -> Result<Self, ConfigError> {
        if output_root.as_os_str().is_empty() {
            return Err(ConfigError::EmptyOutputRoot);
        }
        if monitors.is_empty() {
            return Err(ConfigError::NoSelectedMonitors);
        }
        let monitors = BoundedList::new(monitors).map_err(|_| ConfigError::TooManySelectedMonitors)?;
        if has_duplicate(monitors.as_slice(), |previous, monitor| previous.id == monitor.id || previous.key == monitor.key) {
            return Err(ConfigError::DuplicateSelectedMonitor);
        }
        let calibrations = BoundedList::new(calibrations).map_err(|_| ConfigError::TooManyCalibrations)?;
        if has_duplicate(calibrations.as_slice(), |previous, calibration| previous.device == calibration.device) {
            return Err(ConfigError::DuplicateCalibration);
        }
        let display_ids = monitors.as_slice().iter().map(|m| (m.key.clone(), m.id)).collect();
        Ok(Self { output_root, monitors, display_ids, profile, calibrations })
    }

    /// Seed display identity independently of the capture selection.
    pub fn with_display_ids(mut self, ids: &BTreeMap<DisplayKey, MonitorId>) -> Result<Self, ConfigError> {
        if self.monitors().iter().any(|m| ids.get(&m.key) != Some(&m.id))
            || ids.values().collect::<std::collections::BTreeSet<_>>().len() != ids.len()
        {
            return Err(ConfigError::InvalidDisplayIds);
        }
        self.display_ids.clone_from(ids);
        Ok(self)
    }

    pub(crate) fn with_clipboard(mut self, mode: ClipboardMode) -> Self {
        self.profile.clipboard = mode;
        self
    }

    pub fn output_root(&self) -> &Path {
        &self.output_root
    }

    pub fn monitors(&self) -> &[SelectedMonitor] {
        self.monitors.as_slice()
    }

    pub fn profile(&self) -> &ResolvedProfile {
        &self.profile
    }

    pub fn calibrations(&self) -> &[DeviceCalibration] {
        self.calibrations.as_slice()
    }

    pub fn calibration(&self, device: DeviceId) -> Evidence<DeviceCalibration> {
        Evidence::from_option(self.calibrations().iter().find(|entry| entry.device == device).copied(),
            UnavailableReason::MissingCalibration)
    }

}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    EmptyOutputRoot,
    InvalidDisplayKey,
    InvalidDisplayIds,
    NoSelectedMonitors,
    TooManySelectedMonitors,
    DuplicateSelectedMonitor,
    InvalidExecutableIdentity,
    TooManyApprovedIdentities,
    DuplicateApprovedIdentity,
    TooManyCalibrations,
    DuplicateCalibration,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyOutputRoot => "Choose a recording output directory.",
            Self::InvalidDisplayIds => "Display identifiers are inconsistent with the monitor selection.",
            Self::InvalidDisplayKey => "The display selection key is invalid.",
            Self::NoSelectedMonitors => "Select at least one display.",
            Self::TooManySelectedMonitors => "Too many displays are selected.",
            Self::DuplicateSelectedMonitor => "A display is selected more than once.",
            Self::InvalidExecutableIdentity => "An approved executable identity is invalid.",
            Self::TooManyApprovedIdentities => "Too many executable identities are approved.",
            Self::DuplicateApprovedIdentity => "An executable identity appears more than once.",
            Self::TooManyCalibrations => "Too many input device calibrations are supplied.",
            Self::DuplicateCalibration => "An input device has multiple calibrations.",
        })
    }
}

impl std::error::Error for ConfigError {}
