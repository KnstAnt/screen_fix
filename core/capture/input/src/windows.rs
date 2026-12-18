use std::{
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    process::ExitCode,
};

use screen_fix_native_observation::{
    channel::HelperEndpoint,
    input::{self, Collector, NativeError, Settings, loss::{Backlog, Sent}},
};
use screen_fix_protocol::{
    exit::HelperExit,
    ipc::{CoreToHelper, HelperFailureStage, HelperToCore, InputRegistration, PacketError, Producer},
};
use windows_sys::Win32::{
    Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation},
    System::Threading::SetEvent,
};

pub(super) fn run_child() -> ExitCode {
    match child() {
        Ok(()) => ExitCode::SUCCESS,
        Err(exit) => ExitCode::from(exit.code()),
    }
}

fn child() -> Result<(), HelperExit> {
    let [mapping, wake, parent, buffer] = inherited_handles()?;
    // The parent passed this mapping through CreateProcess's explicit
    // inheritance list. Each process has just one owning endpoint.
    let channel = unsafe { HelperEndpoint::attach(mapping.as_handle()) }.map_err(|_| HelperExit::Mapping)?;
    drop(mapping);
    let mut output = Output::new(channel, buffer);
    let (result, exit) = match receive_settings(&mut output) {
        Ok(settings) => (input::run(settings, parent.as_handle(), wake.as_handle(), &mut output), HelperExit::Run),
        Err(error) => (Err(error), HelperExit::Configuration),
    };
    if let Err(error) = result {
        let _ = output.status(HelperToCore::Failed(error.into_helper_failure()));
        return Err(exit);
    }
    Ok(())
}

fn inherited_handles() -> Result<[OwnedHandle; 4], HelperExit> {
    let handles = handle_arguments().ok_or(HelperExit::Arguments)?;
    for value in handles {
        let mut attributes = 0;
        let handle = value as HANDLE;
        if unsafe { GetHandleInformation(handle, &mut attributes) } == 0
            || attributes & HANDLE_FLAG_INHERIT == 0
            || unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(HelperExit::InheritedHandles);
        }
    }
    // The successful checks above prove four distinct, live inherited handles
    // in this child. Ownership transfers once and their inheritance is cleared.
    Ok(handles.map(|value| unsafe { OwnedHandle::from_raw_handle(value as HANDLE) }))
}

/// The four distinct handle values of `--recorder-child <mapping> <wake> <parent> <buffer>`.
fn handle_arguments() -> Option<[usize; 4]> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.to_str()? != "--recorder-child" { return None; }
    let handles: [usize; 4] = [
        args.next()?.to_str()?.parse().ok()?,
        args.next()?.to_str()?.parse().ok()?,
        args.next()?.to_str()?.parse().ok()?,
        args.next()?.to_str()?.parse().ok()?,
    ];
    if args.next().is_some() || handles.contains(&0) || handles.contains(&usize::MAX)
        || handles.iter().enumerate().any(|(i, h)| handles[..i].contains(h))
    {
        return None;
    }
    Some(handles)
}

struct Output {
    channel: HelperEndpoint,
    buffer: OwnedHandle,
    dirty: bool,
    backlog: Backlog,
}

impl Output {
    fn new(channel: HelperEndpoint, buffer: OwnedHandle) -> Self {
        Self { channel, buffer, dirty: false, backlog: Backlog::default() }
    }

    // Publish before waking. One signal covers the whole collector pass,
    // including progress-only passes and the tail after producer shutdown.
    fn notify(&mut self) -> Result<(), NativeError> {
        if self.dirty && unsafe { SetEvent(self.buffer.as_raw_handle()) } == 0 {
            return Err(transport_error());
        }
        self.dirty = false;
        Ok(())
    }

    fn status(&mut self, record: HelperToCore) -> Result<(), NativeError> {
        if self.channel.send_status(&record).map_err(|_| transport_error())? {
            self.dirty = true;
            self.notify()
        } else {
            Err(transport_error())
        }
    }
}

fn receive_settings(output: &mut Output) -> Result<Settings, NativeError> {
    let Some(CoreToHelper::Configure(config)) = output.channel.receive_configuration()
        .map_err(|_| transport_error())? else {
        return Err(transport_error());
    };
    Ok(Settings { qpc_frequency: config.qpc_frequency, pen_hid: config.pen_hid })
}

impl Collector for Output {
    fn stop_requested(&self) -> bool {
        self.channel.stop_requested()
    }

    fn take_environment(&mut self) -> u32 {
        self.channel.take_environment()
    }

    fn ready(&mut self, registration: InputRegistration) -> Result<(), NativeError> {
        self.status(HelperToCore::Ready(registration))
    }

    fn flush(&mut self) -> Result<(), NativeError> {
        let Self { channel, backlog, dirty, .. } = self;
        backlog.flush(Producer::ALL, |record| send(channel, dirty, record))?;
        self.notify()
    }

    fn finish(&mut self, _parent: BorrowedHandle<'_>) -> Result<(), NativeError> {
        self.flush()
    }

    fn offer(&mut self, record: HelperToCore) -> Result<(), NativeError> {
        let Self { channel, backlog, dirty, .. } = self;
        backlog.offer(record, |record| send(channel, dirty, record))
    }
}

/// A record that cannot be encoded is skipped with a counted gap, and a
/// status record that cannot be encoded is skipped. A gap that cannot be
/// encoded and a corrupt queue break the transport.
fn send(channel: &mut HelperEndpoint, dirty: &mut bool, record: HelperToCore) -> Result<Sent, NativeError> {
    match channel.send(&record) {
        Ok(()) => { *dirty = true; Ok(Sent::Accepted) }
        Err(PacketError::InvalidCursor) => Err(transport_error()),
        Err(_) if matches!(record, HelperToCore::Gap(_)) => Err(transport_error()),
        Err(_) => Ok(Sent::Malformed(record)),
    }
}

fn transport_error() -> NativeError {
    NativeError::without_code(HelperFailureStage::Transport)
}

#[test]
fn r17_ipc_finish_wakes_once_without_waiting_for_room() {
    use screen_fix_native_observation::{channel::{EVIDENCE_SLOTS, RecorderEndpoint}, wake::WakeEvent};
    use screen_fix_protocol::{QpcTick, ipc::ProducerProgress};
    use windows_sys::Win32::{Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT}, System::Threading::WaitForSingleObject};

    let mut reader = RecorderEndpoint::create().unwrap();
    let writer = unsafe { HelperEndpoint::attach(reader.mapping_handle()) }.unwrap();
    let wake = WakeEvent::new(false).unwrap();
    // The test owns wake through the final observation.
    let handle = unsafe { BorrowedHandle::borrow_raw(wake.as_raw_handle()) };
    let mut output = Output::new(writer, handle.try_clone_to_owned().unwrap());
    let progress = |i| HelperToCore::Progress(ProducerProgress {
        producer: Producer::KeyboardHook, before_qpc: QpcTick(i),
    });
    let count = EVIDENCE_SLOTS as i64 + 2;
    for i in 1..=count { output.offer(progress(i)).unwrap(); }
    assert_eq!(unsafe { WaitForSingleObject(wake.as_raw_handle(), 0) }, WAIT_TIMEOUT);
    reader.request_stop();
    assert!(output.stop_requested());
    output.finish(handle).unwrap();
    assert_eq!(unsafe { WaitForSingleObject(wake.as_raw_handle(), 0) }, WAIT_OBJECT_0);
    output.flush().unwrap();
    assert_eq!(unsafe { WaitForSingleObject(wake.as_raw_handle(), 0) }, WAIT_TIMEOUT);
    for i in 3..=count { assert_eq!(reader.receive().unwrap(), Some(progress(i))); }
    assert_eq!(reader.evicted(), 2);
    assert!(reader.receive().unwrap().is_none());
}

#[test]
fn r17_ipc_finish_full_with_real_loss() {
    use screen_fix_native_observation::{channel::{EVIDENCE_SLOTS, RecorderEndpoint}, wake::WakeEvent};
    use screen_fix_protocol::{DeviceId, QpcTick, SourceSequence, ipc::{Receipt, GapCause, ProducerGap}};

    let mut reader = RecorderEndpoint::create().unwrap();
    let writer = unsafe { HelperEndpoint::attach(reader.mapping_handle()) }.unwrap();
    let wake = WakeEvent::new(false).unwrap();
    let handle = unsafe { BorrowedHandle::borrow_raw(wake.as_raw_handle()) };
    let mut output = Output::new(writer, handle.try_clone_to_owned().unwrap());
    let removed = |i: u64| HelperToCore::DeviceRemoved {
        id: DeviceId(1),
        receipt: Receipt { sequence: SourceSequence(i), qpc: QpcTick(i as i64), message_tick_ms: None },
    };
    let last = EVIDENCE_SLOTS as u64 + 1;
    // Previous refusal contract: losing a sequenced record leaves a pending
    // gap when the one final flush also encounters a full ring.
    let mut previous = Backlog::default();
    let refuse = |record| Ok::<_, ()>(Sent::Full(record));
    previous.offer(removed(last), refuse).unwrap();
    assert!(!previous.flush(Producer::ALL, refuse).unwrap());
    assert!(!previous.is_empty());

    for i in 1..=last { output.offer(removed(i)).unwrap(); }
    assert!(output.backlog.is_empty());
    // An actual missing source record, independent of silent IPC eviction.
    let lost = last + 1;
    output.backlog.drop_record(&removed(lost));
    reader.request_stop();
    output.finish(handle).unwrap();
    assert!(output.backlog.is_empty());
    for i in 3..=last { assert_eq!(reader.receive().unwrap(), Some(removed(i))); }
    assert_eq!(reader.receive().unwrap(), Some(HelperToCore::Gap(ProducerGap {
        producer: Producer::DeviceNotifications, cause: GapCause::Overflow,
        first_sequence: SourceSequence(lost), last_sequence: SourceSequence(lost),
        first_qpc: QpcTick(lost as i64), last_qpc: QpcTick(lost as i64),
    })));
    assert_eq!(reader.evicted(), 2);
    assert_eq!(reader.receive().unwrap(), None);
}
