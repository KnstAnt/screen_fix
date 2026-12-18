use std::{collections::{BTreeMap, BTreeSet}, mem::{size_of, size_of_val}, num::NonZeroU32, path::Path};

use screen_fix_elevated::{ForegroundAccess, foreground_access};
use screen_fix_native_observation::identity::ReadFailure;
use screen_fix_protocol::ipc::elevated::{ImagePath, runtime::{ApprovalKey, IdentityClaim}};
use windows::Win32::{Foundation::HWND as NativeWindow, Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute}};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    UI::WindowsAndMessaging::{EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible},
};

use crate::{
    CaptureError,
    config::{ExecutableIdentity, ResolvedCaptureConfig},
    platform::{ApprovedWindows, LauncherChild},
    protocol::{PhysicalRect, ipc::ProcessInstance},
};

use super::{context::identity::{ProcessHandle, WindowProcess, approved_image_index, approved_index, canonical_executable, image_name}, display, os::{self, InventoryFailure}};

pub(crate) fn approved_windows(approved: &[ExecutableIdentity]) -> Result<ApprovedWindows, CaptureError> {
    scan_windows(approved)
}

/// One display enumeration, process snapshot and `EnumWindows` pass for the
/// windows of every `approved` identity and of their launcher children.
fn scan_windows(approved: &[ExecutableIdentity]) -> Result<ApprovedWindows, CaptureError> {
    let displays = display::enumerate().map_err(|error| error.to_error(crate::package::diagnostics::FailureComponent::Capture))?;
    let inventory = process_inventory()?;
    let candidates = process_candidates(&inventory, approved);
    // The direct children of a possible approved process, by PID.
    let children = inventory.iter()
        .filter(|entry| entry.pid != std::process::id() && candidates.contains(&entry.parent))
        .map(|entry| (entry.pid, entry.parent))
        .collect();
    let mut scan = WindowScan {
        approved, candidates, children, bounds: Vec::new(), incomplete: false, shown: BTreeSet::new(), launcher_children: Vec::new(),
    };
    // EnumWindows calls back synchronously on this thread and does not retain the pointer.
    if unsafe { EnumWindows(Some(read_window), (&mut scan as *mut WindowScan<'_>) as LPARAM) } == 0 {
        return Err(error("Windows could not enumerate application windows."));
    }
    let mut monitors = Vec::new();
    for monitor in displays {
        if scan.bounds.iter().any(|bounds| bounds.intersects(monitor.bounds)) {
            monitors.push(monitor.key);
        }
    }
    let launcher_children = scan.launcher_children.into_iter()
        .filter(|(index, _)| !scan.shown.contains(index))
        .map(|(_, child)| child)
        .collect();
    Ok(ApprovedWindows { monitors, evidence_incomplete: scan.incomplete, launcher_children })
}

struct WindowScan<'a> {
    approved: &'a [ExecutableIdentity],
    candidates: BTreeSet<u32>,
    /// Child PID to parent PID.
    children: BTreeMap<u32, u32>,
    bounds: Vec<PhysicalRect>,
    incomplete: bool,
    /// The approved indices with a visible window.
    shown: BTreeSet<usize>,
    /// Launcher children with a visible window, with their approved index.
    launcher_children: Vec<(usize, LauncherChild)>,
}

unsafe extern "system" fn read_window(window: HWND, data: LPARAM) -> i32 {
    let scan = unsafe { &mut *(data as *mut WindowScan<'_>) };
    if unsafe { IsWindowVisible(window) } == 0 || unsafe { IsIconic(window) } != 0 {
        return 1;
    }
    let mut pid = 0;
    if unsafe { GetWindowThreadProcessId(window, &mut pid) } == 0 {
        return 1;
    }
    let candidate = scan.candidates.contains(&pid);
    let parent = scan.children.get(&pid).copied();
    if !candidate && parent.is_none() {
        return 1;
    }
    let hwnd = NativeWindow(window);
    // Only a candidate's unreadable window leaves the approved evidence incomplete.
    let proof = WindowProcess::read(hwnd).filter(|proof| proof.process.pid.get() == pid);
    let image = proof.and_then(|proof| ProcessHandle::open_instance(proof.process)).and_then(|process| process.image_path());
    let (Some(proof), Some(image)) = (proof, image) else {
        scan.incomplete |= candidate;
        return 1;
    };
    let index = match approved_image_index(&image, scan.approved) {
        Ok(Some(index)) => index,
        Ok(None) => {
            if let Some(parent) = parent && !is_cloaked(hwnd)
                && let Some(found) = launcher_child(proof.process, &image, parent, scan.approved)
                && !scan.launcher_children.contains(&found)
            {
                scan.launcher_children.push(found);
            }
            return 1;
        }
        Err(()) => {
            scan.incomplete |= candidate;
            return 1;
        }
    };
    if is_cloaked(hwnd) {
        return 1;
    }
    let mut bounds = windows::Win32::Foundation::RECT::default();
    let extended = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS,
        (&mut bounds as *mut windows::Win32::Foundation::RECT).cast(), size_of_val(&bounds) as u32) }.is_ok();
    let rect = if extended {
        PhysicalRect::new(bounds.left, bounds.top, bounds.right, bounds.bottom)
    } else {
        let mut fallback = RECT::default();
        (unsafe { GetWindowRect(window, &mut fallback) } != 0)
            .then(|| PhysicalRect::new(fallback.left, fallback.top, fallback.right, fallback.bottom)).flatten()
    };
    if let Some(rect) = rect.filter(|_| WindowProcess::read(hwnd) == Some(proof)) {
        scan.bounds.push(rect);
        scan.shown.insert(index);
    } else {
        scan.incomplete = true;
    }
    1
}

fn is_cloaked(hwnd: NativeWindow) -> bool {
    let mut cloaked = 0_u32;
    unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), size_of::<u32>() as u32) }.is_ok() && cloaked != 0
}

/// The process `child`, running `image` and created by PID `parent`, as a
/// launcher child of an approved executable: the parent is a running
/// instance of it created before the child, so a reused PID never matches,
/// and the child's canonical image lies in its directory tree. The relation
/// never approves the child.
fn launcher_child(child: ProcessInstance, image: &str, parent: u32, approved: &[ExecutableIdentity]) -> Option<(usize, LauncherChild)> {
    let pid = NonZeroU32::new(parent).filter(|pid| pid.get() != std::process::id())?;
    let launcher = ProcessHandle::open(pid)?;
    let launcher_created = launcher.instance(pid)?.creation_filetime;
    let index = approved_index(&launcher, approved).ok()??;
    let identity = canonical_executable(Path::new(image))?;
    is_launcher_child(Path::new(identity.executable()), child.creation_filetime, Path::new(approved[index].executable()), launcher_created)
        .then(|| (index, LauncherChild { launcher: approved[index].clone(), child: identity }))
}

/// The pure part of `launcher_child`, on canonical paths and creation FILETIMEs.
fn is_launcher_child(child: &Path, child_created: u64, launcher: &Path, launcher_created: u64) -> bool {
    // A launcher at a root would claim the whole volume or share.
    launcher_created < child_created && child != launcher
        && launcher.parent().filter(|dir| dir.parent().is_some()).is_some_and(|dir| child.starts_with(dir))
}

/// The launcher child relation of the last foreground process instance, so
/// the snapshot and canonicalization run once per new foreground process
/// rather than on every retry.
#[derive(Default)]
pub(super) struct LauncherCache(Option<(ProcessInstance, Option<LauncherChild>)>);

/// The foreground's launcher child relation, if any. Only the startup wait
/// reads it, since it takes a process snapshot.
fn foreground_launcher_child(approved: &[ExecutableIdentity], proof: WindowProcess) -> Option<LauncherChild> {
    // The open handle keeps the PID from reuse while the snapshot is read.
    let process = ProcessHandle::open_instance(proof.process)?;
    let image = process.image_path()?;
    let parent = process_inventory().ok()?.into_iter().find(|entry| entry.pid == proof.process.pid.get())?.parent;
    launcher_child(proof.process, &image, parent, approved).map(|(_, found)| found)
}

/// One complete process snapshot.
fn process_inventory() -> Result<Vec<os::ProcessImage>, CaptureError> {
    let inventory = os::process_image_names(None).map_err(|failure| error(match failure {
        InventoryFailure::Snapshot => "Windows could not enumerate processes to verify approval.",
        InventoryFailure::FirstProcess => "Windows could not read the process inventory.",
    }))?;
    if !inventory.complete {
        return Err(error("Windows could not finish the process inventory."));
    }
    Ok(inventory.images)
}

fn process_candidates(inventory: &[os::ProcessImage], approved: &[ExecutableIdentity]) -> BTreeSet<u32> {
    // The snapshot narrows candidate PIDs only. Authorization requires the
    // subsequently queried full path of a live process.
    let names: BTreeSet<_> = approved.iter().filter_map(|entry| image_name(entry.executable())).collect();
    inventory.iter()
        .filter(|entry| entry.pid != std::process::id() && names.contains(&entry.name.to_lowercase()))
        .map(|entry| entry.pid)
        .collect()
}

/// At least one approved executable is configured. Whether it runs is not a
/// pre-flight condition in M1: the start waits until an approved window is in
/// front (SPEC_ADDENDUM A7.10; the M2 task pre-flight adds FILE-2).
pub(super) fn validate_approved_list(config: &ResolvedCaptureConfig) -> Result<(), CaptureError> {
    if config.profile().approved_identities().is_empty() {
        return Err(error("Choose the executable whose recording is approved."));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct ForegroundApproval {
    proof: WindowProcess,
    elevated: Option<IdentityClaim>,
}

impl ForegroundApproval {
    #[cfg(test)]
    pub(super) fn fixture_ordinary() -> Self {
        let id = std::num::NonZeroU32::MIN;
        Self { proof: WindowProcess {
            window: crate::protocol::WindowId(1), thread: id,
            process: ProcessInstance { pid: id, creation_filetime: 1 },
        }, elevated: None }
    }

    pub(crate) fn still_current(&self) -> bool {
        screen_fix_native_observation::held::on_input_desktop() && WindowProcess::foreground() == Some(self.proof)
    }

    pub(crate) fn elevated(&self) -> Option<&IdentityClaim> {
        self.elevated.as_ref()
    }

    pub(super) fn window(&self) -> WindowProcess { self.proof }

    pub(crate) fn focus_current(&self, expected: screen_fix_protocol::ipc::FocusAtReceipt) -> bool {
        screen_fix_native_observation::windows::FocusSnapshot::read(self.proof)
            .is_some_and(|snapshot| snapshot.matches_identity(expected))
    }
}

pub(super) enum Foreground {
    Approved(ForegroundApproval),
    Unapproved,
    Unknown(CaptureError),
}

impl Foreground {
    /// An approved foreground that requires the elevated collector.
    pub(super) fn is_elevated(&self) -> bool {
        matches!(self, Self::Approved(approval) if approval.elevated.is_some())
    }
}

/// Why the foreground is not the approved application. It only feeds the
/// development log (A7.5: enum reasons and booleans, never paths or names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotApproved {
    /// The foreground window or its process could not be read.
    Read(ReadFailure),
    /// The window belongs to the Screen Fix process.
    OwnWindow,
    /// The foreground is not the expected window.
    ExpectedMismatch,
    /// The foreground image is not an approved executable. `same_file_name`:
    /// its file name equals an approved one, ignoring case; `canonicalized`:
    /// its canonical identity could be read; `launcher_child`: it is the
    /// launcher child of an approved executable.
    ExeNotApproved { same_file_name: bool, canonicalized: bool, launcher_child: bool },
}

impl std::fmt::Display for NotApproved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(ReadFailure::NoForegroundWindow) => f.write_str("no_foreground_window"),
            Self::Read(ReadFailure::WindowOwnerUnreadable) => f.write_str("window_owner_unreadable"),
            Self::Read(ReadFailure::ProcessOpenFailed(code)) => write!(f, "process_open_failed native_code={code}"),
            Self::Read(ReadFailure::ProcessInstanceFailed) => f.write_str("process_instance_failed"),
            Self::Read(ReadFailure::ForegroundChangedDuringRead) => f.write_str("foreground_changed_during_read"),
            Self::OwnWindow => f.write_str("own_window"),
            Self::ExpectedMismatch => f.write_str("expected_mismatch"),
            Self::ExeNotApproved { same_file_name, canonicalized, launcher_child } => write!(f,
                "exe_not_approved same_file_name={same_file_name} canonicalized={canonicalized} launcher_child={launcher_child} matched_after_canonical=false"),
        }
    }
}

/// The startup admission check's view of the foreground. A foreground that
/// is not approved carries its launcher child relation, for the Recorder only.
pub(crate) enum ForegroundCheck {
    Approved(ForegroundApproval),
    NotApproved(NotApproved, Option<LauncherChild>),
}

/// The approved foreground, the reason it is not approved yet, or the failure
/// to verify it. A missing foreground window (a desktop switch) is not
/// approved yet; the next check sees the hold or a window.
pub(super) fn validate_foreground(config: &ResolvedCaptureConfig, launchers: &mut LauncherCache) -> Result<ForegroundCheck, CaptureError> {
    let proof = match WindowProcess::foreground_detailed() {
        Ok(proof) => proof,
        Err(failure) => return Ok(ForegroundCheck::NotApproved(NotApproved::Read(failure), None)),
    };
    Ok(match foreground_of(config, None, proof)? {
        Ok(approval) => ForegroundCheck::Approved(approval),
        Err(NotApproved::ExeNotApproved { same_file_name, canonicalized, .. }) => {
            let found = match &launchers.0 {
                Some((instance, found)) if *instance == proof.process => found.clone(),
                _ => {
                    let found = foreground_launcher_child(config.profile().approved_identities(), proof);
                    launchers.0 = Some((proof.process, found.clone()));
                    found
                }
            };
            let reason = NotApproved::ExeNotApproved { same_file_name, canonicalized, launcher_child: found.is_some() };
            ForegroundCheck::NotApproved(reason, found)
        }
        Err(reason) => ForegroundCheck::NotApproved(reason, None),
    })
}

pub(super) fn classify_expected_foreground(config: &ResolvedCaptureConfig, expected: Option<WindowProcess>) -> Foreground {
    match foreground(config, expected) {
        Ok(Ok(approval)) => Foreground::Approved(approval),
        Ok(Err(_)) => Foreground::Unapproved,
        Err(failure) => Foreground::Unknown(failure),
    }
}

fn foreground(config: &ResolvedCaptureConfig, expected: Option<WindowProcess>) -> Result<Result<ForegroundApproval, NotApproved>, CaptureError> {
    let proof = WindowProcess::foreground()
        .ok_or_else(|| error("The foreground window could not be verified. Bring the approved application forward and retry."))?;
    foreground_of(config, expected, proof)
}

fn foreground_of(
    config: &ResolvedCaptureConfig, expected: Option<WindowProcess>, proof: WindowProcess,
) -> Result<Result<ForegroundApproval, NotApproved>, CaptureError> {
    if expected.is_some_and(|expected| expected != proof) {
        return Ok(Err(NotApproved::ExpectedMismatch));
    }
    if proof.process.pid.get() == std::process::id() {
        return Ok(Err(NotApproved::OwnWindow));
    }
    let process = ProcessHandle::open_instance(proof.process)
        .ok_or_else(|| error("The foreground process identity could not be verified."))?;
    let image = process.image_path()
        .ok_or_else(|| error("The full path of the foreground application could not be verified."))?;
    let approved = config.profile().approved_identities();
    let Some(index) = approved_image_index(&image, approved)
        .map_err(|()| error("The full path of the foreground application could not be verified."))? else {
        return Ok(Err(not_approved_image(&image, approved)));
    };
    let access = match foreground_access(proof.process, &image) {
        Ok(access) => access,
        Err(failure) => {
            if expected.is_some() && (failure == screen_fix_elevated::Failure::TargetChanged
                || !screen_fix_native_observation::held::on_input_desktop()
                || WindowProcess::foreground() != Some(proof))
            {
                return Err(foreground_changed());
            }
            return Err(foreground_access_error(failure));
        }
    };
    let elevated = match access {
        ForegroundAccess::Ordinary => None,
        ForegroundAccess::Elevated => Some(IdentityClaim {
            target: proof.into(),
            approval: ApprovalKey::new(approved[index].executable())
                .map_err(|_| error("The approved executable path exceeds the elevated capture limit."))?,
            image: ImagePath::new(&image)
                .map_err(|_| error("The observed executable path exceeds the elevated capture limit."))?,
        }),
    };
    let approval = ForegroundApproval { proof, elevated };
    if !approval.still_current() {
        return Err(if expected.is_none() && approval.elevated().is_some() {
            foreground_access_error(screen_fix_elevated::Failure::TargetChanged)
        } else {
            foreground_changed()
        });
    }
    Ok(Ok(approval))
}

/// Privacy-safe hints on how an unapproved image relates to the approved
/// identities; neither path nor file name leaves this function.
fn not_approved_image(image: &str, approved: &[ExecutableIdentity]) -> NotApproved {
    let name = image_name(image);
    NotApproved::ExeNotApproved {
        same_file_name: name.is_some() && approved.iter().any(|entry| image_name(entry.executable()) == name),
        canonicalized: canonical_executable(Path::new(image)).is_some(),
        launcher_child: false,
    }
}

fn foreground_changed() -> CaptureError {
    error("The foreground window changed while approval was being verified. Retry with the approved application in front.")
}

fn foreground_access_error(failure: screen_fix_elevated::Failure) -> CaptureError {
    CaptureError::elevated(crate::session::SourceFailure::elevated(
        crate::session::SourceStage::Foreground, failure, false))
}

pub(crate) fn resolve_executable(path: &Path) -> Result<ExecutableIdentity, CaptureError> {
    canonical_executable(path).ok_or_else(|| error("The selected executable could not be resolved to its full Windows path."))
}

pub(super) fn window_coverage(config: &ResolvedCaptureConfig) -> crate::session::WindowCoverage {
    let approved = config.profile().approved_identities();
    if approved.is_empty() {
        return crate::session::WindowCoverage { unselected: 0, incomplete: false };
    }
    match scan_windows(approved) {
        Ok(windows) => crate::session::WindowCoverage {
            unselected: windows.monitors.iter()
                .filter(|key| !config.monitors().iter().any(|entry| entry.key == **key))
                .count(),
            incomplete: windows.evidence_incomplete,
        },
        Err(_) => crate::session::WindowCoverage { unselected: 0, incomplete: true },
    }
}

fn error(message: &'static str) -> CaptureError {
    CaptureError::owned(crate::package::diagnostics::FailureComponent::Context, "Verify approved application readiness", None, message.into())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::is_launcher_child;

    const LAUNCHER: &str = r"S:\Portable\AppPortable.exe";

    #[test]
    fn launcher_child_lies_inside_the_launcher_directory() {
        let launcher = Path::new(LAUNCHER);
        assert!(is_launcher_child(Path::new(r"S:\Portable\App\bin\App.exe"), 2, launcher, 1));
        assert!(!is_launcher_child(Path::new(r"S:\PortableX\App.exe"), 2, launcher, 1));
        assert!(!is_launcher_child(Path::new(r"S:\Other\App.exe"), 2, launcher, 1));
        assert!(!is_launcher_child(launcher, 2, launcher, 1));
    }

    #[test]
    fn launcher_at_a_root_has_no_children() {
        assert!(!is_launcher_child(Path::new(r"S:\Sub\Child.exe"), 2, Path::new(r"S:\App.exe"), 1));
    }

    #[test]
    fn launcher_child_requires_its_parent_created_first() {
        let child = Path::new(r"S:\Portable\App\App.exe");
        assert!(is_launcher_child(child, 2, Path::new(LAUNCHER), 1));
        assert!(!is_launcher_child(child, 1, Path::new(LAUNCHER), 1));
        assert!(!is_launcher_child(child, 1, Path::new(LAUNCHER), 2));
    }
}
