//! Process exit codes of the Recorder's child processes.
//!
//! Every early exit has its own small code so that the Recorder's dev.log
//! names the failing step. Any non-zero code is a failure; the codes carry no
//! other meaning and never change the Recorder's handling. Collector codes lie
//! in 32..=63, below Rust's panic code 101.
//!
//! | Code | Process | Exit |
//! |---|---|---|
//! | 0 | both | Normal exit |
//! | 2 | input helper | The command line is not `--recorder-child` with three distinct handle values |
//! | 3 | input helper | An inherited handle is not live and inheritable, or its inheritance could not be cleared |
//! | 4 | input helper | The channel mapping could not be attached |
//! | 5 | input helper | The input configuration was not received (also reported as `Failed`) |
//! | 6 | input helper | A producer failed after configuration (its stage is reported as `Failed`) |
//! | 32 | elevated collector | `DeploymentRequired` |
//! | 33 | elevated collector | `InstalledPath` |
//! | 34 | elevated collector | `InstalledPermissions` |
//! | 35 | elevated collector | `InstalledSignature` |
//! | 36 | elevated collector | `RevocationUnknown` |
//! | 37 | elevated collector | `ReleaseMismatch` |
//! | 38 | elevated collector | `ProcessIdentity` |
//! | 39 | elevated collector | `TokenIdentity` |
//! | 40 | elevated collector | `Arguments` |
//! | 41 | elevated collector | `Busy` |
//! | 42 | elevated collector | `ReadinessDeadline` |
//! | 43 | elevated collector | `CleanupDeadline` |
//! | 44 | elevated collector | `Cancelled` |
//! | 45 | elevated collector | `PeerExited` |
//! | 46 | elevated collector | `PipeSecurity` |
//! | 47 | elevated collector | `PipeConnection` |
//! | 48 | elevated collector | `PipePeer` |
//! | 49 | elevated collector | `Transport` |
//! | 50 | elevated collector | `Protocol` |
//! | 51 | elevated collector | `Cryptography` |
//! | 52 | elevated collector | `Supervisor` |
//! | 53 | elevated collector | `LeaseExpired` |
//! | 54 | elevated collector | `Witness` |
//! | 55 | elevated collector | `TargetChanged` |
//! | 56 | elevated collector | `TargetAccess` |
//! | 57 | elevated collector | `ScopeClosed` |
//! | 58 | elevated collector | `RequiredRegistration` |
//! | 59 | elevated collector | `StandardHelperUnavailable` |
//! | 60 | elevated collector | `RequiredHook` |
//! | 61 | elevated collector | `NativeProducer` |
//! | 63 | elevated collector | `ConsentDenied`, `ConsentLaunch`, `ConsentDeadline`: raised by the Recorder before the collector runs, never a collector exit |
//! | 101 | both | Panic (Rust runtime) |

use crate::SourceFailureReason;

/// The input helper's exit codes (see the module table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HelperExit {
    Arguments = 2,
    InheritedHandles = 3,
    Mapping = 4,
    Configuration = 5,
    Run = 6,
}

impl HelperExit {
    pub const ALL: [Self; 5] = [Self::Arguments, Self::InheritedHandles, Self::Mapping, Self::Configuration, Self::Run];

    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The early exit a process exit code denotes, if any.
    pub fn from_code(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|exit| u32::from(exit.code()) == code)
    }
}

/// The exit code of a Rust panic.
pub const PANIC_EXIT: u8 = 101;

/// The elevated collector's exit code for a failure with `reason` (see the module table).
pub const fn collector_exit_code(reason: SourceFailureReason) -> u8 {
    use SourceFailureReason as Reason;
    match reason {
        Reason::DeploymentRequired => 32,
        Reason::InstalledPath => 33,
        Reason::InstalledPermissions => 34,
        Reason::InstalledSignature => 35,
        Reason::RevocationUnknown => 36,
        Reason::ReleaseMismatch => 37,
        Reason::ProcessIdentity => 38,
        Reason::TokenIdentity => 39,
        Reason::Arguments => 40,
        Reason::Busy => 41,
        Reason::ReadinessDeadline => 42,
        Reason::CleanupDeadline => 43,
        Reason::Cancelled => 44,
        Reason::PeerExited => 45,
        Reason::PipeSecurity => 46,
        Reason::PipeConnection => 47,
        Reason::PipePeer => 48,
        Reason::Transport => 49,
        Reason::Protocol => 50,
        Reason::Cryptography => 51,
        Reason::Supervisor => 52,
        Reason::LeaseExpired => 53,
        Reason::Witness => 54,
        Reason::TargetChanged => 55,
        Reason::TargetAccess => 56,
        Reason::ScopeClosed => 57,
        Reason::RequiredRegistration => 58,
        Reason::StandardHelperUnavailable => 59,
        Reason::RequiredHook => 60,
        Reason::NativeProducer => 61,
        Reason::ConsentDenied | Reason::ConsentLaunch | Reason::ConsentDeadline => 63,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceFailureReason as Reason;

    /// The reasons the Recorder raises before the collector runs; they share code 63.
    const RECORDER_ONLY: [Reason; 3] = [Reason::ConsentDenied, Reason::ConsentLaunch, Reason::ConsentDeadline];

    #[test]
    fn exit_codes_are_distinct() {
        let reasons = [
            Reason::DeploymentRequired,
            Reason::InstalledPath,
            Reason::InstalledPermissions,
            Reason::InstalledSignature,
            Reason::RevocationUnknown,
            Reason::ReleaseMismatch,
            Reason::ProcessIdentity,
            Reason::TokenIdentity,
            Reason::Arguments,
            Reason::Busy,
            Reason::ConsentDenied,
            Reason::ConsentLaunch,
            Reason::ConsentDeadline,
            Reason::ReadinessDeadline,
            Reason::CleanupDeadline,
            Reason::Cancelled,
            Reason::PeerExited,
            Reason::PipeSecurity,
            Reason::PipeConnection,
            Reason::PipePeer,
            Reason::Transport,
            Reason::Protocol,
            Reason::Cryptography,
            Reason::Supervisor,
            Reason::LeaseExpired,
            Reason::Witness,
            Reason::TargetChanged,
            Reason::TargetAccess,
            Reason::ScopeClosed,
            Reason::RequiredRegistration,
            Reason::StandardHelperUnavailable,
            Reason::RequiredHook,
            Reason::NativeProducer,
        ];
        let mut codes: Vec<u8> = HelperExit::ALL.iter().map(|exit| exit.code()).collect();
        codes.push(PANIC_EXIT);
        for reason in reasons {
            let code = collector_exit_code(reason);
            assert!((32..=63).contains(&code), "{reason:?}");
            if !RECORDER_ONLY.contains(&reason) {
                codes.push(code);
            }
        }
        codes.push(collector_exit_code(Reason::ConsentDenied));
        assert!(RECORDER_ONLY.iter().all(|reason| collector_exit_code(*reason) == 63));
        assert!(codes.iter().all(|code| *code != 0));
        let count = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), count);
    }
}
