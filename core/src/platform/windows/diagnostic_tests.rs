//! Pure conversion/report serialization regressions; no native capture or I/O.

use std::io;

use super::*;
use crate::{package::diagnostics::{Failure, cause::technical_error}, session::fault::FaultLog};

fn converted(kind: io::ErrorKind, message: &'static str) -> CaptureError {
    io_error("Repair recording", technical_error(kind, message)).to_error(FailureComponent::Video)
}

fn context() -> DiagnosticContext {
    let worker = WorkerSession::still_fixture("diagnostic-fixture".into());
    DiagnosticContext::for_config(worker.config())
}

#[test]
fn io_causes_survive_fault_selection_and_both_snapshot_entry_points() {
    let first = converted(io::ErrorKind::InvalidData, "Invalid capture uncertainty");
    let other = converted(io::ErrorKind::InvalidData, "Invalid repair journal row");
    let interrupted = converted(io::ErrorKind::Interrupted, "Transfer PNG correction to the final owner");
    assert_eq!(first.attempt_stage(), crate::AttemptStage::BeforeAdmission);
    assert!(first.remedy().is_none());
    let mut log = FaultLog::default();
    for error in [&first, &first, &other, &interrupted] {
        log.record(FaultReport::attempt(error), None);
    }
    let outcome = log.outcome();
    assert_eq!(outcome.additional.len(), 2, "repeat deduplicates, distinct same-kind cause survives");
    let snapshot = outcome.error.unwrap().with_additional_failure(outcome.additional[0])
        .with_additional_failure(outcome.additional[1]).into_diagnostic();
    let json = serde_json::to_value(snapshot).unwrap();
    assert_eq!(json["failure"]["component"], "video");
    assert_eq!(json["failure"]["io"]["kind"], "InvalidData");
    assert_eq!(json["failure"]["io"]["cause"]["message"], "Invalid capture uncertainty");
    assert_eq!(json["additional_failures"][0]["io"]["cause"]["message"], "Invalid repair journal row");
    assert_eq!(json["additional_failures"][1]["io"]["kind"], "Interrupted");

    // The per-monitor reporter receives Failure directly, without CaptureCause.
    let direct = serde_json::to_value(DiagnosticSnapshot::new(other.failure())).unwrap();
    assert_eq!(direct["failure"]["io"]["cause"]["message"], "Invalid repair journal row");
    assert!(other.to_string().contains("Invalid repair journal row"));
    let contextual = serde_json::to_value(first.with_additional_failure(other.failure()).with_context(context()).into_diagnostic()).unwrap();
    assert!(contextual.get("additional_failures").is_none());
    assert_eq!(contextual["context"]["additional_failures"].as_array().unwrap().len(), 1);
}

#[test]
fn serde_and_unknown_custom_errors_never_expose_captured_values() {
    #[derive(serde::Deserialize)]
    enum Source { Ordinary }
    let payload = "clipboard-password-marker";
    let json_error = serde_json::from_value::<Source>(serde_json::json!(payload)).err().unwrap();
    assert!(json_error.to_string().contains(payload), "fixture must exercise serde's value-bearing error");
    let error = io_error("Read provenance", io::Error::other(json_error)).to_error(FailureComponent::Stills);
    let message = error.to_string();
    let encoded = serde_json::to_string(&error.into_diagnostic()).unwrap();
    assert!(!message.contains(payload) && !encoded.contains(payload));
    assert!(encoded.contains("\"category\":\"data\""));
    let unknown = io_error("Read provenance", io::Error::new(io::ErrorKind::InvalidInput, payload));
    assert!(!unknown.to_string().contains(payload));
    let encoded = serde_json::to_value(unknown.to_error(FailureComponent::Stills).into_diagnostic()).unwrap();
    assert_eq!(encoded["failure"]["io"]["kind"], "InvalidInput");
    assert_eq!(encoded["failure"]["io"]["cause"]["type"], "unavailable");
}

#[test]
fn native_codes_and_nested_owner_survive_io_conversion() {
    let native = io_error("Write repair", io::Error::from_raw_os_error(5)).to_error(FailureComponent::Video);
    assert_eq!(native.failure().native_code(), Some(core::HRESULT::from_win32(5).0));
    let original = converted(io::ErrorKind::TimedOut, "Recording repair was interrupted")
        .with_remedy(Some(crate::Remedy::InstallMediaFeaturePack));
    let expected = serde_json::to_value(DiagnosticSnapshot::new(original.failure())).unwrap();
    let nested = io_error("Outer repair", io::Error::other(original)).to_error(FailureComponent::Stills);
    assert_eq!(nested.remedy(), Some(crate::Remedy::InstallMediaFeaturePack));
    assert_eq!(serde_json::to_value(nested.into_diagnostic()).unwrap()["failure"], expected["failure"]);
}

#[test]
fn wrapped_journal_error_keeps_underlying_kind_and_safe_cause() {
    let journal = JournalError { stream: StreamId::Frames, step: JournalStep::Append,
        source: Some(technical_error(io::ErrorKind::InvalidData, "Invalid repair journal row")) };
    let nested = io_error("Correct recording", io::Error::other(journal)).to_error(FailureComponent::Video);
    let json = serde_json::to_value(nested.into_diagnostic()).unwrap();
    assert_eq!(json["failure"]["component"], "video");
    assert_eq!(json["failure"]["operation"], "Correct recording");
    assert_eq!(json["failure"]["io"]["kind"], "Other");
    assert_eq!(json["failure"]["io"]["source_kind"], "InvalidData");
    assert_eq!(json["failure"]["io"]["context"]["step"], "append");
    assert_eq!(json["failure"]["io"]["cause"]["message"], "Invalid repair journal row");
}

#[test]
fn io_report_detail_does_not_change_health_row_schema() {
    let detailed = converted(io::ErrorKind::Interrupted, "Transfer PNG correction to the final owner").failure();
    let row = serde_json::to_value(detailed.without_report_detail()).unwrap();
    assert!(row.get("io").is_none());
    let baseline = serde_json::to_value(Failure::new(FailureComponent::Video, "Repair recording", None)).unwrap();
    assert_eq!(row, baseline);
}

#[test]
fn package_io_conversion_retains_raw_native_code_and_sanitizes_serde() {
    use crate::package::metadata::PackageOperation;
    let native = package_error(PackageError::Io { operation: PackageOperation::PublishManifest, source: io::Error::from_raw_os_error(5) });
    assert_eq!(native.failure().native_code(), Some(5));
    let error = serde_json::from_value::<u64>(serde_json::json!("captured-private-value")).unwrap_err();
    let error = package_error(PackageError::Io { operation: PackageOperation::EncodeManifest, source: io::Error::other(error) });
    assert!(!error.to_string().contains("captured-private-value"));
    let json = serde_json::to_value(error.into_diagnostic()).unwrap();
    assert_eq!(json["failure"]["component"], "package_metadata");
    assert_eq!(json["failure"]["io"]["cause"]["category"], "data");
}

#[test]
fn wrapped_package_failure_retains_probe_attribution_and_source_facts() {
    use crate::package::metadata::PackageOperation;
    let package = PackageError::Io { operation: PackageOperation::PublishManifest,
        source: technical_error(io::ErrorKind::TimedOut, "The recording deadline expired") };
    let capture = io_error("Finish repair", io::Error::other(package)).to_error(FailureComponent::Video);
    let json = serde_json::to_value(capture.into_diagnostic()).unwrap();
    assert_eq!(json["failure"]["component"], "video");
    assert_eq!(json["failure"]["operation"], "Finish repair");
    assert_eq!(json["failure"]["io"]["kind"], "Other");
    assert_eq!(json["failure"]["io"]["source_kind"], "TimedOut");
    assert_eq!(json["failure"]["io"]["cause"]["message"], "The recording deadline expired");
    let package = PackageError::Io { operation: PackageOperation::PublishManifest,
        source: io::Error::from_raw_os_error(5) };
    let capture = io_error("Finish repair", io::Error::other(package)).to_error(FailureComponent::Video);
    let native_json = serde_json::to_value(capture.into_diagnostic()).unwrap();
    assert_eq!(native_json["failure"]["io"]["source_native_code"], 5);
    let capture = io_error("Validate repaired package", io::Error::other(PackageError::InvalidManifest)).to_error(FailureComponent::Video);
    let json = serde_json::to_value(capture.into_diagnostic()).unwrap();
    assert_eq!(json["failure"]["io"]["cause"]["message"], "The recording manifest is invalid.");
}

#[test]
fn technical_display_is_bounded_and_control_free_without_changing_io_kind() {
    const MESSAGE: &str = "Diagnostic\ncontrol\r\t\u{1b} character padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding padding";
    let original = technical_error(io::ErrorKind::Interrupted, MESSAGE);
    assert_eq!(original.kind(), io::ErrorKind::Interrupted);
    let probe = io_error("Transfer correction", original);
    assert_eq!(probe.kind(), ProbeKind::Other, "I/O conversion must not introduce a recovery classification");
    let json = serde_json::to_value(probe.to_error(FailureComponent::Stills).into_diagnostic()).unwrap();
    let message = json["failure"]["io"]["cause"]["message"].as_str().unwrap();
    assert!(message.len() <= 192 && message.bytes().all(|byte| byte.is_ascii_graphic() || byte == b' '));
}

#[test]
fn serde_io_error_keeps_underlying_kind_and_native_code() {
    struct Denied;
    impl io::Read for Denied {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Err(io::Error::from_raw_os_error(5)) }
    }
    let source = serde_json::from_reader::<_, serde_json::Value>(Denied).unwrap_err();
    let capture = io_error("Read provenance", io::Error::other(source)).to_error(FailureComponent::Video);
    let json = serde_json::to_value(capture.into_diagnostic()).unwrap();
    assert_eq!(json["failure"]["io"]["cause"]["category"], "io");
    assert_eq!(json["failure"]["io"]["cause"]["io_kind"], "PermissionDenied");
    assert_eq!(json["failure"]["io"]["cause"]["native_code"], 5);
}
