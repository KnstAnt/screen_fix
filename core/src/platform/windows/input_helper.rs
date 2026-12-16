//! The recording worker owns this child, its job and its anonymous channel.
//! A child is launched once, in the recorder's Windows session and token.

use std::{
    collections::VecDeque,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            ResumeThread, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
    },
};

use screen_fix_native_observation::{channel::{EVIDENCE_SLOTS, RecorderEndpoint}, wake::WakeEvent};

#[cfg(feature = "dev-log")]
use crate::{devlog::devlog, protocol::{DeviceId, ipc::EnvironmentChange}};

use crate::protocol::{
    QpcTick, SourceSequence,
    ipc::{ConfigureInput, CoreToHelper, HelperFailure, HelperFailureStage, HelperToCore,
        InputRegistration, PacketError, Producer},
};

// Standard SYNCHRONIZE access granted on the child copy of the parent process handle.
const WAIT_ONLY: u32 = 0x0010_0000;
const CLEANUP_WAIT: Duration = Duration::from_millis(750);
pub(super) const READY_WAIT: Duration = Duration::from_secs(5);
const HELPER_NAME: &str = "screen-fix-input-helper.exe";

#[derive(Debug)]
pub(super) enum HelperError {
    Missing,
    Windows(&'static str, io::Error),
    Protocol(PacketError),
    Reported(HelperFailure),
    UnexpectedExit(u32),
    ReadyTimeout,
    ShutdownTimeout,
    SuspectedHookLoss(Producer),
    ProducerStalled(Producer),
}

/// The startup owner waits for actual child cleanup after the buffer releases its job.
pub(super) struct HelperExit(std::sync::Arc<OwnedHandle>);

impl Drop for HelperExit {
    fn drop(&mut self) {
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), CLEANUP_WAIT.as_millis() as u32) };
    }
}

pub(super) struct HelperShutdown {
    deadline: Instant,
}

#[cfg(feature = "dev-log")]
type BatchEntry = (Instant, HelperToCore);
#[cfg(not(feature = "dev-log"))]
type BatchEntry = HelperToCore;

pub(super) struct InputHelper {
    channel: RecorderEndpoint,
    batch: VecDeque<BatchEntry>,
    #[cfg(feature = "dev-log")]
    traffic: crate::devlog::traffic::Counts,
    #[cfg(feature = "dev-log")]
    deferred: u64,
    #[cfg(feature = "dev-log")]
    invalidated: usize,
    wake: WakeEvent,
    process: std::sync::Arc<OwnedHandle>,
    // Closing this is the last-resort process cleanup, including parent crash.
    job: Option<OwnedHandle>,
    received: [Option<(SourceSequence, QpcTick)>; Producer::ALL.len()],
    progress: [Option<QpcTick>; Producer::ALL.len()],
    registration: Option<InputRegistration>,
    /// Devices already logged as present (`dev-log` only): the helper repeats
    /// its inventory, and dev.log names each device once while it is present.
    #[cfg(feature = "dev-log")]
    logged_devices: std::collections::BTreeSet<DeviceId>,
}

#[derive(Debug, PartialEq, Eq)]
enum Intake { Deferred, Full, Empty }

/// Keep a batch in place when admission changes during intake. A retained
/// batch consumes its original share of the ring-sized processing budget.
fn stage_batch<T>(batch: &mut VecDeque<T>, mut receive: impl FnMut() -> Result<Option<T>, PacketError>,
    dispatch: impl FnOnce() -> bool) -> Result<Intake, PacketError> {
    let mut state = Intake::Full;
    for _ in batch.len()..EVIDENCE_SLOTS {
        let Some(record) = receive()? else { state = Intake::Empty; break; };
        batch.push_back(record);
    }
    Ok(if dispatch() { state } else { Intake::Deferred })
}

#[cfg(feature = "dev-log")]
impl Drop for InputHelper {
    fn drop(&mut self) {
        self.traffic.abandoned.fetch_add(self.invalidated as u64, std::sync::atomic::Ordering::Relaxed);
        crate::devlog::batch(|batch| {
            self.traffic.report_into(batch, "input_local_batch", "record", "drop", EVIDENCE_SLOTS);
            crate::devlog::devlog!(batch; "fifo", "input_local_pending={} deferred={} invalidated={} ipc_sender_counts=NA",
                self.batch.len(), self.deferred, self.invalidated);
        });
    }
}

impl InputHelper {
    pub(super) fn start(config: ConfigureInput) -> Result<(HelperExit, Self), HelperError> {
        let exe = std::env::current_exe().map_err(|error|
            HelperError::Windows("Find the recorder executable", error))?.with_file_name(HELPER_NAME);
        Self::start_at(config, exe)
    }

    fn start_at(config: ConfigureInput, exe: std::path::PathBuf) -> Result<(HelperExit, Self), HelperError> {
        let executable = super::wide(&exe);
        let mut channel = RecorderEndpoint::create()
            .map_err(|error| HelperError::Windows("Create the anonymous input channel", error))?;
        if !channel.configure(&CoreToHelper::Configure(config)).map_err(HelperError::Protocol)? {
            return Err(HelperError::Protocol(PacketError::InvalidRecord("Input configuration queue was full.")));
        }
        // Both objects start non-inheritable. Only the explicit duplicates below
        // enter the launch list, and their parent copies close after CreateProcessW.
        let wake = WakeEvent::new(false).map_err(|error| HelperError::Windows("Create the input control wake", error))?;
        let job = configured_job()?;
        let parent = unsafe { GetCurrentProcess() };
        let mapping_for_child = duplicate(channel.mapping_handle().as_raw_handle(), None)?;
        let wake_for_child = duplicate(wake.as_raw_handle(), None)?;
        let parent_for_child = duplicate(parent, Some(WAIT_ONLY))?;
        let handles = [
            mapping_for_child.as_raw_handle(), wake_for_child.as_raw_handle(), parent_for_child.as_raw_handle(),
        ];
        let mut attributes = HandleList::new()?;
        attributes.set_handles(&handles)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.pointer();
        // argv[0] has no user-controlled characters. The separate application
        // argument supplies an explicit absolute path, with no PATH search.
        let arguments = format!("{HELPER_NAME} --recorder-child {} {} {}",
            handles[0] as usize, handles[1] as usize, handles[2] as usize);
        let mut arguments = super::wide(&arguments);
        let mut child = PROCESS_INFORMATION::default();
        let result = unsafe {
            CreateProcessW(executable.as_ptr(), arguments.as_mut_ptr(), null(), null(), 1,
                CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                null(), null(), &startup.StartupInfo, &mut child)
        };
        if result == 0 {
            let error = io::Error::last_os_error();
            return Err(match error.kind() {
                io::ErrorKind::NotFound => HelperError::Missing,
                _ => HelperError::Windows("Start the installed input helper", error),
            });
        }
        // Successful CreateProcessW returns two independently owned handles.
        let process = unsafe { OwnedHandle::from_raw_handle(child.hProcess) };
        let thread = unsafe { OwnedHandle::from_raw_handle(child.hThread) };
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) } == 0 {
            let failure = native_error("Attach the input helper to the recorder job");
            // The child is still suspended and no callback has run.
            unsafe { TerminateProcess(process.as_raw_handle(), 1) };
            return Err(failure);
        }
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(native_error("Resume the input helper"));
        }
        let process = std::sync::Arc::new(process);
        Ok((HelperExit(process.clone()), Self {
            channel, batch: VecDeque::new(), wake, process, job: Some(job), received: [None; Producer::ALL.len()], progress: [None; Producer::ALL.len()], registration: None,
            #[cfg(feature = "dev-log")]
            traffic: Default::default(),
            #[cfg(feature = "dev-log")]
            deferred: 0,
            #[cfg(feature = "dev-log")]
            invalidated: 0,
            #[cfg(feature = "dev-log")]
            logged_devices: Default::default(),
        }))
    }

    pub(super) fn poll(&mut self, dispatch: impl FnOnce() -> bool, consume: impl FnMut(HelperToCore)) -> Result<(), HelperError> {
        if self.drain(dispatch, consume)? == Intake::Deferred { return Ok(()); }
        self.poll_status()?;
        if let Some(code) = self.exit_code()? {
            self.poll_status()?;
            return Err(HelperError::UnexpectedExit(code));
        }
        Ok(())
    }

    pub(super) fn poll_status(&mut self) -> Result<Option<InputRegistration>, HelperError> {
        let Some(record) = self.channel.receive_status().map_err(HelperError::Protocol)? else {
            return Ok(self.registration);
        };
        match record {
            HelperToCore::Ready(registration) if self.registration.is_none() => {
                self.registration = Some(registration);
                Ok(self.registration)
            }
            HelperToCore::Failed(failure) => Err(HelperError::Reported(failure)),
            _ => Err(HelperError::Protocol(PacketError::InvalidRecord("Unexpected input helper status."))),
        }
    }

    fn drain(&mut self, dispatch: impl FnOnce() -> bool, mut consume: impl FnMut(HelperToCore))
        -> Result<Intake, HelperError> {
        #[cfg(not(feature = "dev-log"))]
        let intake = stage_batch(&mut self.batch, || self.channel.receive(), dispatch);
        #[cfg(feature = "dev-log")]
        let intake = {
            use std::sync::atomic::Ordering::Relaxed;
            let before = self.batch.len();
            let result = stage_batch(&mut self.batch, || self.channel.receive().map(|record|
                record.map(|value| (Instant::now(), value))), dispatch);
            let added = (self.batch.len() - before) as u64;
            self.traffic.attempts.fetch_add(added, Relaxed);
            self.traffic.accepted.fetch_add(added, Relaxed);
            self.traffic.peak(self.batch.len() as u64);
            if matches!(result, Ok(Intake::Deferred)) { self.deferred += 1; }
            result
        };
        if matches!(intake, Ok(Intake::Deferred)) { return Ok(Intake::Deferred); }
        // On protocol failure still dispatch the valid prefix before reporting it.
        while let Some(record) = self.batch.pop_front() {
            #[cfg(feature = "dev-log")]
            let record = { self.traffic.received(record.0.elapsed()); record.1 };
            if let Err(error) = self.validate(&record) {
                #[cfg(feature = "dev-log")]
                { self.invalidated += self.batch.len(); }
                self.batch.clear();
                return Err(error);
            }
            #[cfg(feature = "dev-log")]
            devlog_record(&record, &mut self.logged_devices);
            consume(record);
        }
        intake.map_err(HelperError::Protocol)
    }

    fn validate(&mut self, record: &HelperToCore) -> Result<(), HelperError> {
        let (producer, first, last, first_qpc, last_qpc) = match record {
            HelperToCore::Input(input) => {
                let receipt = input.receipt;
                (input.sample.producer(), receipt.sequence, receipt.sequence, receipt.qpc, receipt.qpc)
            }
            HelperToCore::DeviceArrived { receipt, .. } | HelperToCore::DeviceRemoved { receipt, .. } =>
                (Producer::DeviceNotifications, receipt.sequence, receipt.sequence, receipt.qpc, receipt.qpc),
            HelperToCore::Gap(gap) => (gap.producer, gap.first_sequence, gap.last_sequence, gap.first_qpc, gap.last_qpc),
            HelperToCore::Environment(_) | HelperToCore::OptionalUnavailable { .. } => return Ok(()),
            HelperToCore::Progress(progress) => {
                let bound = &mut self.progress[progress.producer.index()];
                if bound.is_some_and(|previous| progress.before_qpc < previous) {
                    return Err(HelperError::Protocol(PacketError::InvalidRecord("An input progress bound moved backward.")));
                }
                *bound = Some(progress.before_qpc);
                return Ok(());
            }
            _ => return Err(HelperError::Protocol(PacketError::InvalidRecord("Input status used the evidence queue."))),
        };
        let index = producer.index();
        let previous = &mut self.received[index];
        let next = previous.map_or(Some(1), |(seq, _)| seq.0.checked_add(1));
        let ordered = next.is_some_and(|next| match producer {
            Producer::RawInput | Producer::DeviceNotifications | Producer::OptionalHid => first.0 >= next,
            Producer::KeyboardHook | Producer::PointerHook => first.0 == next,
        });
        if !ordered || first_qpc.0 < 0
            || self.progress[index].is_some_and(|bound| first_qpc < bound)
            || previous.is_some_and(|(_, at)| first_qpc < at)
        {
            return Err(HelperError::Protocol(PacketError::InvalidRecord("An input producer prefix is inconsistent.")));
        }
        *previous = Some((last, last_qpc));
        Ok(())
    }

    pub(super) fn exit_code(&self) -> Result<Option<u32>, HelperError> {
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
                    return Err(native_error("Read the input helper exit code"));
                }
                Ok(Some(code))
            }
            _ => Err(native_error("Wait for the input helper")),
        }
    }

    pub(super) fn notify(&mut self, changes: u32) -> Result<(), HelperError> {
        if changes == 0 { return Ok(()); }
        self.channel.notify_environment(changes);
        self.signal()
    }

    pub(super) fn retire(&mut self) {
        drop(self.job.take());
    }

    pub(super) fn begin_shutdown(&mut self, limit: Option<Instant>) -> Result<HelperShutdown, HelperError> {
        self.channel.request_stop();
        self.signal()?;
        let normal = Instant::now() + CLEANUP_WAIT;
        Ok(HelperShutdown { deadline: limit.map_or(normal, |limit| normal.min(limit)) })
    }

    pub(super) fn poll_shutdown(&mut self, stop: &HelperShutdown, consume: impl FnMut(HelperToCore))
        -> Result<bool, HelperError> {
        // An empty ring certifies the tail only when exit was observed before reading.
        let exited = self.exit_code()?;
        let empty = self.drain(|| true, consume)? == Intake::Empty;
        if let Some(code) = exited && empty {
            self.poll_status()?;
            return if code == 0 { Ok(true) } else { Err(HelperError::UnexpectedExit(code)) };
        }
        if Instant::now() >= stop.deadline {
            drop(self.job.take());
            return Err(HelperError::ShutdownTimeout);
        }
        Ok(false)
    }

    fn signal(&self) -> Result<(), HelperError> {
        self.wake.set().map_err(|error| HelperError::Windows("Wake the input helper", error))
    }
}

/// A brief dev.log line for a status-like helper record. Input and progress
/// records are not logged; a device logs its id and kind only, never its
/// descriptor strings, and only when it becomes present.
#[cfg(feature = "dev-log")]
fn devlog_record(record: &HelperToCore, logged_devices: &mut std::collections::BTreeSet<DeviceId>) {
    match record {
        HelperToCore::DeviceArrived { descriptor, .. } => if logged_devices.insert(descriptor.id) {
            devlog!("input", "device arrived id={:?} kind={:?}", descriptor.id, descriptor.kind);
        },
        HelperToCore::DeviceRemoved { id, .. } => if logged_devices.remove(id) {
            devlog!("input", "device removed id={id:?}");
        },
        HelperToCore::Gap(gap) => devlog!("input", "helper gap producer={:?} cause={:?} records={}", gap.producer, gap.cause,
            gap.last_sequence.0.saturating_sub(gap.first_sequence.0).saturating_add(1)),
        HelperToCore::Environment(state) => devlog!("input", "helper environment changes={:?} swapped_buttons={}",
            EnvironmentChange::ALL.iter().filter(|change| state.changes & change.bit() != 0).collect::<Vec<_>>(), state.swapped_buttons),
        HelperToCore::OptionalUnavailable { collection, .. } => devlog!("input", "optional collection unavailable {collection:?}"),
        _ => {}
    }
}

fn configured_job() -> Result<OwnedHandle, HelperError> {
    let job = own(unsafe { CreateJobObjectW(null(), null()) }, "Create the input helper job")?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe { SetInformationJobObject(job.as_raw_handle(), JobObjectExtendedLimitInformation,
        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32) } == 0
    {
        return Err(native_error("Set input helper job limits"));
    }
    Ok(job)
}

fn duplicate(source: HANDLE, access: Option<u32>) -> Result<OwnedHandle, HelperError> {
    let parent = unsafe { GetCurrentProcess() };
    let mut duplicate = null_mut();
    let flags = if access.is_some() { 0 } else { DUPLICATE_SAME_ACCESS };
    if unsafe { DuplicateHandle(parent, source, parent, &mut duplicate, access.unwrap_or(0), 1, flags) } == 0 {
        return Err(native_error("Prepare input helper handle inheritance"));
    }
    own(duplicate, "Prepare input helper handle inheritance")
}

fn own(handle: HANDLE, stage: &'static str) -> Result<OwnedHandle, HelperError> {
    if handle.is_null() {
        return Err(native_error(stage));
    }
    // All callers pass handles just returned by successful creation or duplication.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn native_error(stage: &'static str) -> HelperError {
    HelperError::Windows(stage, io::Error::last_os_error())
}

/// Owns aligned storage for the Win32 attribute list across CreateProcessW.
/// The caller retains the backing handle array through that call.
struct HandleList(Vec<usize>);

impl HandleList {
    fn new() -> Result<Self, HelperError> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(native_error("Measure the input helper handle list"));
        }
        let mut entries = vec![0; bytes.div_ceil(size_of::<usize>())];
        if unsafe { InitializeProcThreadAttributeList(entries.as_mut_ptr().cast(), 1, 0, &mut bytes) } == 0 {
            return Err(native_error("Initialize the input helper handle list"));
        }
        Ok(Self(entries))
    }

    fn pointer(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    fn set_handles(&mut self, handles: &[HANDLE]) -> Result<(), HelperError> {
        if unsafe {
            UpdateProcThreadAttribute(self.pointer(), 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(), std::mem::size_of_val(handles), null_mut(), null())
        } == 0 {
            return Err(native_error("Restrict inherited input helper handles"));
        }
        Ok(())
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.pointer()) };
    }
}

impl HelperError {
    /// The variant and its typed detail for dev.log: never OS message text.
    pub(super) fn devlog_detail(&self) -> String {
        match self {
            Self::Missing => "Missing".into(),
            Self::Windows(stage, error) => format!("Windows({stage:?}, os_error={:?})", error.raw_os_error()),
            Self::Protocol(error) => format!("Protocol({error:?})"),
            Self::Reported(failure) => format!("Reported({failure:?})"),
            Self::UnexpectedExit(code) => format!("UnexpectedExit(exit_code={code} {:?})",
                crate::protocol::exit::HelperExit::from_code(*code)),
            Self::ReadyTimeout => "ReadyTimeout".into(),
            Self::ShutdownTimeout => "ShutdownTimeout".into(),
            Self::SuspectedHookLoss(producer) => format!("SuspectedHookLoss(producer={producer:?})"),
            Self::ProducerStalled(producer) => format!("ProducerStalled(producer={producer:?})"),
        }
    }

    /// The operation text reported for this failure.
    fn stage(&self) -> &'static str {
        match self {
            Self::Missing => "The installed screen-fix-input-helper.exe is missing",
            Self::Windows(stage, _) => *stage,
            Self::Protocol(PacketError::UnsupportedVersion(_)) => "The installed input helper protocol version differs",
            Self::Protocol(_) => "The input helper returned an invalid IPC record",
            Self::Reported(failure) => match failure.stage {
                HelperFailureStage::Startup => "Initialize the input helper",
                HelperFailureStage::PowerThrottling => "Disable input helper execution-speed power throttling",
                HelperFailureStage::ClockMismatch => "Match the input helper QPC frequency",
                HelperFailureStage::RawInputRegistration => "Verify input helper Raw Input registrations",
                HelperFailureStage::DeviceDiscovery => "Discover input devices",
                HelperFailureStage::KeyboardHook => "Install or monitor the input helper keyboard hook",
                HelperFailureStage::PointerHook => "Install or monitor the input helper mouse hook",
                HelperFailureStage::MessageLoop => "Run the input helper message loop",
                HelperFailureStage::Transport => "Run input helper IPC",
            },
            Self::UnexpectedExit(_) => "The input helper exited unexpectedly",
            Self::ReadyTimeout => "The input helper did not report readiness in time",
            Self::ShutdownTimeout => "The input helper did not finish normal cleanup in time",
            Self::SuspectedHookLoss(producer) => match producer {
                Producer::KeyboardHook => "The keyboard hook stopped producing callbacks during keyboard input",
                Producer::PointerHook => "The mouse hook stopped producing callbacks during mouse input",
                _ => "An input hook stopped producing callbacks",
            },
            Self::ProducerStalled(producer) => match producer {
                Producer::RawInput => "Raw Input progress stalled",
                Producer::DeviceNotifications => "Input device-notification progress stalled",
                Producer::KeyboardHook => "Keyboard-hook progress stalled",
                Producer::PointerHook => "Mouse-hook progress stalled",
                Producer::OptionalHid => "Optional HID progress stalled",
            },
        }
    }

    /// The native code as reported: a Win32 error, or the process exit code
    /// of an unexpected exit.
    fn native_code(&self) -> Option<i32> {
        match self {
            Self::Windows(_, error) => error.raw_os_error(),
            Self::Reported(failure) => failure.native_code,
            Self::UnexpectedExit(code) => Some(*code as i32),
            _ => None,
        }
    }

    fn raw_input_registration(&self) -> Option<crate::protocol::ipc::RawInputRegistrationMismatch> {
        match self {
            Self::Reported(failure) => failure.raw_input_registration,
            _ => None,
        }
    }

    pub(super) fn runtime_failure(
        &self, at: crate::protocol::SessionTimeUs, first_missing: crate::protocol::SessionTimeUs,
    ) -> crate::platform::windows::controller::InputFailure {
        use crate::{
            package::{diagnostics::{Failure, FailureComponent}, metadata::InputBlindReason},
            platform::windows::controller::InputFailure,
        };
        let reason = match self {
            Self::UnexpectedExit(_) => InputBlindReason::HelperExited,
            Self::ShutdownTimeout => InputBlindReason::HelperCleanupFailed,
            Self::SuspectedHookLoss(_) => InputBlindReason::HookLost,
            Self::ProducerStalled(_) => InputBlindReason::ProducerStall,
            Self::Reported(failure) => match failure.stage {
                HelperFailureStage::RawInputRegistration => InputBlindReason::RegistrationLost,
                HelperFailureStage::KeyboardHook | HelperFailureStage::PointerHook => InputBlindReason::HookLost,
                _ => InputBlindReason::HelperCommunicationFailed,
            },
            _ => InputBlindReason::HelperCommunicationFailed,
        };
        let operation = self.stage();
        let mut failure = Failure::new(FailureComponent::InputHelper, operation, self.native_code());
        failure.raw_input_registration = self.raw_input_registration();
        InputFailure { operation, at, first_missing: first_missing.min(at), reason, failure }
    }
}

impl From<HelperError> for super::ProbeError {
    fn from(error: HelperError) -> Self {
        use windows::core::{Error, HRESULT};
        let code = error.native_code().map(|code| match error {
            // The process exit code is kept as reported; it is not a Win32 error.
            HelperError::UnexpectedExit(_) => HRESULT(code),
            _ => HRESULT::from_win32(code as u32),
        });
        Self::new(error.stage())
            .with_source(code.map(Error::from_hresult))
            .with_raw_input_registration(error.raw_input_registration())
            .owned_by(crate::package::diagnostics::FailureComponent::InputHelper)
    }
}

#[test]
fn resume_during_intake_keeps_the_batch_in_fifo_order() {
    let mut batch = VecDeque::new();
    let paused = std::cell::Cell::new(true);
    let mut first = [1_usize, 2].into_iter();
    let intake = stage_batch(&mut batch, || {
        let item = first.next();
        if item == Some(2) { paused.set(false); }
        Ok(item)
    }, || paused.get()).unwrap();
    #[cfg(feature = "dev-log")]
    println!("PERF_FIFO input_batch capacity={EVIDENCE_SLOTS} intake={intake:?} retained={}", batch.len());
    assert_eq!(intake, Intake::Deferred);
    assert_eq!(batch.len(), 2);

    let mut next = 3..;
    assert_eq!(stage_batch(&mut batch, || Ok(next.next()), || true).unwrap(), Intake::Full);
    assert!(batch.drain(..).eq(1..=EVIDENCE_SLOTS));
    assert_eq!(next.next(), Some(EVIDENCE_SLOTS + 1));
    assert_eq!(stage_batch(&mut batch, || Ok(None), || true).unwrap(), Intake::Empty);
}

#[cfg(all(test,feature="dev-log"))]
#[path="joint_native.rs"]
mod joint_native;
