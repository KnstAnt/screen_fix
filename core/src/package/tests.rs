//! The package gates on synthetic attempts whose journals the real writer
//! produced (E6), and the journal bytes of that writer.

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use serde_json::json;

use crate::protocol::{AttemptId, MonitorId, SegmentId, SessionTimeUs, StreamId};

use super::{
    ArtifactKind,
    journal::{FinalRow, JournalIngress, JournalLimits, JournalOwner, StreamSummary},
    journal_file,
    metadata::{
        AttemptManifest, CaptureDisposition, HealthSummary, InputBlind, InputBlindReason, MANIFEST_VERSION, PackageError,
        PackageReader, PackageState,
    },
    outcome::{LossEvidence, LossReason, SuppressionClass},
    row::BlindRow,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A scratch attempt directory, removed when dropped.
pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new(name: &str) -> std::io::Result<Self> {
        let root = std::env::temp_dir().join(format!("screen-fix-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("raw"))?;
        Ok(Self(root))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn at(us: i64) -> SessionTimeUs {
    SessionTimeUs(us)
}

/// Write one stream's journal through the real owner and close it.
fn journal(
    root: &Path, stream: StreamId, write: impl FnOnce(&mut JournalIngress) -> TestResult, finals: Vec<FinalRow>,
) -> TestResult<StreamSummary> {
    let (mut ingress, owner) =
        JournalOwner::spawn(stream, root.join(journal_file(stream)), JournalLimits::for_stream(stream), |_| {})?;
    write(&mut ingress)?;
    // The writer drains until its ingress closes.
    drop(ingress);
    Ok(owner.finish_with(finals)?)
}

/// A paused context interval, and input rows around and inside it: a press
/// and release, a gap, a blind interval, a suppression interval and a final
/// blind row of an activity loss.
fn synthetic_attempt(root: &Path) -> TestResult {
    let context = journal(root, StreamId::Context, |context| {
        context.try_submit(at(100), json!({ "kind": "foreground", "approved": true, "window": 1 }))?;
        context.submit_boundary(at(200), [json!({ "kind": "pause", "cutoff_t_us": 200, "reasons": ["user"] })])?;
        context.submit_boundary(at(300), [
            json!({ "kind": "discontinuity", "start_t_us": 200, "end_t_us": 300 }),
            json!({ "kind": "resume" }),
        ])?;
        Ok(())
    }, Vec::new())?;
    let device = json!({ "status": "observed", "detail": 1 });
    let finals = vec![FinalRow::Blind(InputBlind { start_t_us: at(400), end_t_us: at(450), reason: InputBlindReason::HelperExited })];
    let input = journal(root, StreamId::Input, |input| {
        input.try_submit(at(110), json!({ "kind": "key_down", "vk": 65, "repeat": false, "device": device }))?;
        input.try_submit(at(120), json!({ "kind": "key_up", "vk": 65, "device": device }))?;
        let count = NonZeroU64::MIN.saturating_add(2);
        input.record_loss(LossEvidence::ordinary(LossReason::MatcherCapacity, None, count, at(130), at(140)), at(150))?;
        let blind = BlindRow::new(InputBlindReason::HookLost, at(200), at(300), &[]).value()?;
        input.submit_boundary(at(250), [blind])?;
        // A precision touchpad report after the pause (schema §4.4).
        input.try_submit(at(305), json!({
            "kind": "touchpad_report", "device": device, "report_id": 1, "sub_index": 0, "usage_page": 13, "usage": 5,
            "fields": [], "report_reference": "00".repeat(16), "source_clock": null,
            "contact_frame": { "status": "unavailable_capacity" },
        }))?;
        input.try_submit(at(400), json!({
            "kind": "suppressed_interval", "start_t_us": 310, "end_t_us": 390, "reason": "not_approved",
        }))?;
        input.record_suppressed(SuppressionClass::NotApproved, 2);
        Ok(())
    }, finals)?;
    let streams: BTreeMap<_, _> = [(StreamId::Context, context), (StreamId::Input, input)].into();
    let manifest = AttemptManifest {
                approval_revision: None,        encoder_negotiation: None,
        version: MANIFEST_VERSION, attempt_id: AttemptId::new("synthetic")?, state: PackageState::Incomplete,
        capture: CaptureDisposition::StoppedBeforeFirstFrame, selected_displays: vec![MonitorId(1)], profile: None,
        clock: None, os: None, monitor_capture: Vec::new(), monitor_epochs: Vec::new(), failed_step: None,
        health: Some(HealthSummary::new(&streams, Vec::new(), 0, Vec::new())), streams,
        monitor_video: Vec::new(), input_capture: None, input_registration: None, source_evidence: None, png: None,
        images: None, cursors: None, disk_preflight: None,
    };
    fs::write(root.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

/// The writer's bytes: `seq` first, the stamped receipt, a null source time,
/// the gap before the row that admitted it, and the final blind row.
#[test]
fn journal_bytes() -> TestResult {
    let scratch = Scratch::new("journal-bytes")?;
    synthetic_attempt(&scratch.0)?;
    let input = fs::read_to_string(scratch.0.join(journal_file(StreamId::Input)))?;
    assert_eq!(input.lines().collect::<Vec<_>>(), [
        r#"{"seq":1,"device":{"detail":1,"status":"observed"},"kind":"key_down","recv_t_us":110,"repeat":false,"source_t_us":null,"vk":65}"#,
        r#"{"seq":2,"device":{"detail":1,"status":"observed"},"kind":"key_up","recv_t_us":120,"source_t_us":null,"vk":65}"#,
        r#"{"seq":3,"count":3,"count_known":true,"first_recv_t_us":130,"kind":"gap","last_recv_t_us":140,"producer":null,"reason":"matcher_capacity","recv_t_us":250,"source_t_us":null}"#,
        r#"{"seq":4,"end_us":300,"kind":"blind","reason":"hook_lost","recv_t_us":250,"source_t_us":null,"start_us":200}"#,
        r#"{"seq":5,"contact_frame":{"status":"unavailable_capacity"},"device":{"detail":1,"status":"observed"},"fields":[],"kind":"touchpad_report","recv_t_us":305,"report_id":1,"report_reference":"00000000000000000000000000000000","source_clock":null,"source_t_us":null,"sub_index":0,"usage":5,"usage_page":13}"#,
        r#"{"seq":6,"end_t_us":390,"kind":"suppressed_interval","reason":"not_approved","recv_t_us":400,"source_t_us":null,"start_t_us":310}"#,
        r#"{"seq":7,"end_us":450,"kind":"blind","reason":"helper_exited","recv_t_us":450,"source_t_us":null,"start_us":400}"#,
    ]);
    let context = fs::read_to_string(scratch.0.join(journal_file(StreamId::Context)))?;
    assert_eq!(context.lines().collect::<Vec<_>>(), [
        r#"{"seq":1,"approved":true,"kind":"foreground","recv_t_us":100,"source_t_us":null,"window":1}"#,
        r#"{"seq":2,"cutoff_t_us":200,"kind":"pause","reasons":["user"],"recv_t_us":200,"source_t_us":null}"#,
        r#"{"seq":3,"end_t_us":300,"kind":"discontinuity","recv_t_us":300,"source_t_us":null,"start_t_us":200}"#,
        r#"{"seq":4,"kind":"resume","recv_t_us":300,"source_t_us":null}"#,
    ]);
    Ok(())
}

/// The reader reconciles the writer's summaries and passes gates 1-4; a
/// corrupted gap count no longer reconciles.
#[test]
fn package_gates() -> TestResult {
    let scratch = Scratch::new("package-gates")?;
    synthetic_attempt(&scratch.0)?;
    let reader = PackageReader::open(&scratch.0)?;
    let input = &reader.manifest().streams[&StreamId::Input];
    assert_eq!((input.rows, input.data_rows, input.gap_rows, input.dropped), (7, 5, 1, 3));
    assert_eq!((input.blind_rows, input.suppressed_interval_rows, input.suppressed_interval_us, input.offered), (2, 1, 80, 10));
    assert_eq!(reader.manifest().streams[&StreamId::Context].pause_rows, 1);
    reader.validate_gates()?;

    let path = scratch.0.join(journal_file(StreamId::Input));
    let journal = fs::read_to_string(&path)?;
    fs::write(&path, journal.replacen(r#""count":3,"#, r#""count":4,"#, 1))?;
    assert!(matches!(reader.validate_gates(), Err(PackageError::InvalidJournal { stream: StreamId::Input, .. })));
    Ok(())
}

/// Deserialize a manifest part from its serialized form.
fn parse<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> TestResult<T> {
    Ok(serde_json::from_value(value)?)
}

/// The still image's digest; any 64 lowercase hex digits name an image.
fn image_digest() -> String {
    "ab".repeat(32)
}

/// A complete attempt with a profile, so every gate applies strictly, on
/// monitor 1. Context: a pause from 200 with its discontinuity and resume
/// rows at 300; the pause covers slot 3 of monitor 1 at 30 fps. Input: presses and releases, and a key held at the pause
/// cutoff that a synthetic release closes there. Frames: a slot without a
/// sample, two encoded slots of segment 1 (the second a repeat) and, after
/// the paused slot 3, slot 4 in segment 2. Stills: a still of input action row 3 naming an
/// inventoried PNG. The segment files are placeholders of their listed size:
/// `validate_gates` checks only their size, and the decode part of gate 2
/// (`verify_attempt`) is not run on this attempt.
pub(super) fn complete_attempt(root: &Path) -> TestResult {
    let context = journal(root, StreamId::Context, |context| {
        context.try_submit(at(100), json!({ "kind": "foreground", "approved": true, "window": 1 }))?;
        context.submit_boundary(at(200), [json!({
            "kind": "pause", "cutoff_t_us": 200, "reasons": ["user"],
            "paused_slots": [{ "monitor": 1, "fps": 30, "first_paused_slot": 3 }], "paused_slots_all_monitors": true,
        })])?;
        context.submit_boundary(at(300), [
            json!({ "kind": "discontinuity", "start_t_us": 200, "end_t_us": 300 }),
            json!({
                "kind": "resume",
                "paused_slots": [{ "monitor": 1, "fps": 30, "first_paused_slot": 3, "end_slot_exclusive": 4 }],
            }),
        ])?;
        Ok(())
    }, Vec::new())?;
    let device = json!({ "status": "observed", "detail": 1 });
    let input = journal(root, StreamId::Input, |input| {
        input.try_submit(at(110), json!({ "kind": "key_down", "vk": 65, "repeat": false, "device": device }))?;
        input.try_submit(at(120), json!({ "kind": "key_up", "vk": 65, "device": device }))?;
        input.try_submit(at(150), json!({ "kind": "pointer_down", "button": "left", "device": device }))?;
        input.try_submit(at(160), json!({ "kind": "pointer_up", "button": "left", "device": device }))?;
        input.try_submit(at(190), json!({ "kind": "key_down", "vk": 16, "repeat": false, "device": device }))?;
        input.submit_boundary(at(200), [json!({ "kind": "key_up", "vk": 16, "synthetic": true, "device": device })])?;
        input.try_submit(at(350), json!({ "kind": "key_down", "vk": 65, "repeat": false, "device": device }))?;
        input.try_submit(at(360), json!({ "kind": "key_up", "vk": 65, "device": device }))?;
        Ok(())
    }, Vec::new())?;
    let frame = |sequence: u64| json!({ "monitor": 1, "epoch": 1, "sequence": sequence });
    let encoded = |slot: u64, pts_us: i64, segment: u32, index: i64, sequence: u64, repeated: bool| json!({
        "monitor": 1, "slot": slot, "pts_us": pts_us, "admission_epoch": 1, "encoded": true, "repeated": repeated,
        "segment": segment, "frame_in_segment": index, "pts_100ns": index * 500, "duration_100ns": 500,
        "frame_id": frame(sequence), "geometry_version": 1,
    });
    let frames = journal(root, StreamId::Frames, |frames| {
        frames.try_submit(at(50), json!({
            "monitor": 1, "slot": 0, "pts_us": 0, "admission_epoch": 1, "encoded": false, "reason": "before_first_frame",
        }))?;
        frames.try_submit(at(110), encoded(1, 100, 1, 0, 2, false))?;
        frames.try_submit(at(160), encoded(2, 150, 1, 1, 2, true))?;
        frames.try_submit(at(310), encoded(4, 300, 2, 0, 3, false))?;
        Ok(())
    }, Vec::new())?;
    let mut image = Vec::new();
    let mut encoder = png::Encoder::new(&mut image, 2, 2);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&[0; 16])?;
    writer.finish()?;
    let file = format!("images/{}.png", image_digest());
    fs::create_dir_all(root.join("raw/images"))?;
    fs::write(root.join("raw").join(&file), &image)?;
    let stills = journal(root, StreamId::Stills, |stills| {
        stills.try_submit(at(160), json!({
            "kind": "still", "trigger": "pre_action", "trigger_t_us": 150, "event_ref": { "stream": "input", "seq": 3 },
            "monitor": 1, "geometry": { "monitor": 1, "epoch": 1 }, "frame": { "id": frame(2) },
            "file": file, "width": 2, "height": 2,
        }))?;
        Ok(())
    }, Vec::new())?;

    let placeholder = b"synthetic segment";
    fs::create_dir_all(root.join(ArtifactKind::video_dir(MonitorId(1))))?;
    let segment = |id: u32, frames: u64, start: i64, sequence: u64| -> TestResult<serde_json::Value> {
        let kind = ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(id) };
        fs::write(root.join(kind.relative_uri()), placeholder)?;
        Ok(json!({
            "monitor": 1, "segment": id, "frame_count": frames, "common_start_us": start,
            "local_end_100ns": frames * 500, "published_bytes": placeholder.len(),
            "encoding": {
                "admission_epoch": 1, "first_frame": frame(sequence), "first_geometry": 1, "fps": 30, "software": true,
                "configured_peak_bitrate": 1, "configured_mean_bitrate": 1,
            },
            "geometry": { "display_id": "synthetic", "desktop_rect": [0, 0, 2, 2], "source_size": [2, 2], "video_size": [2, 2] },
        }))
    };
    let video = json!({
        "monitor": 1, "fps": 30, "degraded": false, "slots": 4, "encoded": 3, "unavailable": false,
        "counters": {
            "indexed_encoded": 3, "repeated": 1, "changed_frame_arrived_late": 0,
            "missing_by_reason": { "before_first_frame": 1 },
        },
        "segments": [segment(1, 2, 100, 2)?, segment(2, 1, 300, 3)?],
    });
    let mode = json!({
        "device_path": "synthetic",
        "geometry": { "id": { "monitor": 1, "epoch": 1 }, "bounds": { "left": 0, "top": 0, "right": 2, "bottom": 2 }, "dpi_x": 96, "dpi_y": 96 },
        "capture_epoch": 1, "refresh_numerator": 60, "refresh_denominator": 1, "rotation": 1, "primary": true, "hdr": false,
        "sdr_white_level": null, "conversion": "sdr", "tone_map": null, "fp16_fallback_hresult": null,
        "border_visible": false, "cursor_in_pixels": false, "video_connected": true,
    });
    let boundary = json!({ "epoch": 1, "qpc": 5000, "time": 400 });
    let registration = json!({
        "raw_keyboard": true, "raw_pointer": true, "keyboard_hook": true, "pointer_hook": true, "pen_hid": false,
        "touchpad": false, "multi_axis": false, "hook_timeout": "absent",
    });
    let streams: BTreeMap<_, _> =
        [(StreamId::Context, context), (StreamId::Input, input), (StreamId::Frames, frames), (StreamId::Stills, stills)].into();
    let manifest = AttemptManifest {
                approval_revision: None,        encoder_negotiation: None,
        version: MANIFEST_VERSION, attempt_id: AttemptId::new("complete")?, state: PackageState::Complete,
        capture: CaptureDisposition::Recorded, selected_displays: vec![MonitorId(1)],
        profile: Some(parse(json!({
            "m1_stub_revision": 1, "approved_executable_count": 1, "requested_capture_fps": 30, "clipboard_opt_in": false,
            "pen_hid_requested": false, "device_calibrations": [], "unspecified_device_calibration": "missing_calibration",
        }))?),
        clock: Some(parse(json!({
            "origin": { "origin_qpc": 1000, "qpc_frequency": 10_000_000 },
            "utc_anchors": [{ "admission_epoch": 1, "sample": { "qpc": 1000, "utc_filetime_100ns": 1, "qpc_bracket_ticks": 1 } }],
            "stop": boundary, "last_admitted_boundary": boundary,
        }))?),
        os: None, monitor_capture: vec![parse(mode.clone())?], monitor_epochs: vec![parse(mode)?], failed_step: None,
        health: Some(HealthSummary::new(&streams, Vec::new(), 0, Vec::new())), streams,
        monitor_video: vec![parse(video)?],
        input_capture: Some(parse(json!({
            "registration": registration, "publication": "approved_receipt_gate", "transport_overflow": false, "blind": null,
        }))?),
        input_registration: Some(parse(registration)?), source_evidence: None, png: None,
        images: Some(vec![parse(json!({ "file": format!("raw/{file}"), "bytes": image.len(), "width": 2, "height": 2 }))?]),
        cursors: Some(Vec::new()), disk_preflight: None,
    };
    fs::write(root.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

/// The complete attempt passes the strict gates: frames rows mapped to two
/// segments, with a repeated slot and a slot without a sample; a still that
/// names an inventoried image and an input action row; and a pause with its
/// discontinuity and resume rows, at whose cutoff a synthetic release closes
/// a held key.
#[test]
fn complete_attempt_gates() -> TestResult {
    let scratch = Scratch::new("complete-gates")?;
    complete_attempt(&scratch.0)?;
    let reader = PackageReader::open(&scratch.0)?;
    let manifest = reader.manifest();
    assert_eq!((manifest.state, manifest.capture), (PackageState::Complete, CaptureDisposition::Recorded));
    assert!(manifest.profile.is_some());
    let rows: Vec<_> = manifest.streams.iter().map(|(stream, summary)| (*stream, summary.rows)).collect();
    assert_eq!(rows, [(StreamId::Input, 8), (StreamId::Context, 4), (StreamId::Frames, 4), (StreamId::Stills, 1)]);
    reader.validate_gates()?;
    Ok(())
}

/// The gates' error on a copy of the complete attempt in which `from` is
/// replaced by `to` in row `row` of the `stream` journal.
fn corrupted(name: &str, stream: StreamId, row: usize, from: &str, to: &str) -> TestResult<PackageError> {
    let scratch = Scratch::new(name)?;
    complete_attempt(&scratch.0)?;
    let path = scratch.0.join(journal_file(stream));
    let mut lines: Vec<_> = fs::read_to_string(&path)?.lines().map(str::to_owned).collect();
    let line = &mut lines[row - 1];
    assert!(line.contains(from), "row {row} of the {stream:?} journal has no {from}");
    *line = line.replacen(from, to, 1);
    fs::write(&path, lines.join("\n") + "\n")?;
    let reader = PackageReader::open(&scratch.0)?;
    Ok(reader.validate_gates().err().ok_or("the corrupted attempt passed the gates")?)
}

/// Gate 1: a `seq` out of order, and a receipt before the previous row's.
#[test]
fn gate_1_order() -> TestResult {
    let error = corrupted("gate1-seq", StreamId::Frames, 2, r#"{"seq":2,"#, r#"{"seq":3,"#)?;
    assert!(matches!(error, PackageError::InvalidJournal { stream: StreamId::Frames, row: 2 }), "{error}");
    let error = corrupted("gate1-receipt", StreamId::Input, 2, r#""recv_t_us":120"#, r#""recv_t_us":105"#)?;
    assert!(matches!(error, PackageError::InvalidJournal { stream: StreamId::Input, row: 2 }), "{error}");
    Ok(())
}

/// Gate 2: a frames row naming the wrong segment, a still naming an image
/// that is not inventoried, and a still whose event reference names a
/// synthetic release instead of an action row.
#[test]
fn gate_2_mapping() -> TestResult {
    let error = corrupted("gate2-frame", StreamId::Frames, 4, r#""segment":2"#, r#""segment":1"#)?;
    assert!(matches!(error, PackageError::InvalidJournal { stream: StreamId::Frames, row: 4 }), "{error}");
    let error = corrupted("gate2-image", StreamId::Stills, 1, r#""file":"images/ab"#, r#""file":"images/cd"#)?;
    assert!(matches!(error, PackageError::ArtifactNotInventoried(ArtifactKind::StillImage(_))), "{error}");
    let error = corrupted("gate2-event", StreamId::Stills, 1, r#""seq":3,"stream""#, r#""seq":6,"stream""#)?;
    assert!(matches!(error, PackageError::GateViolation {
        gate: 2, stream: StreamId::Stills, row: 1, reason: "the event reference names no input action row",
    }), "{error}");
    Ok(())
}

/// Strict slot contiguity: a slot jump that no resume range explains, and
/// a jump past a resume range with the wrong end.
#[test]
fn slot_jumps() -> TestResult {
    let error = corrupted("slot-jump", StreamId::Frames, 4, r#""slot":4"#, r#""slot":5"#)?;
    assert!(matches!(error, PackageError::InvalidJournal { stream: StreamId::Frames, row: 4 }), "{error}");
    let error = corrupted("slot-range", StreamId::Context, 4, r#""end_slot_exclusive":4"#, r#""end_slot_exclusive":5"#)?;
    assert!(matches!(error, PackageError::InvalidJournal { stream: StreamId::Frames, row: 4 }), "{error}");
    Ok(())
}

/// Gate 3: a key held at the pause cutoff without its synthetic release, and
/// a key still pressed at Stop.
#[test]
fn gate_3_boundaries() -> TestResult {
    let error = corrupted("gate3-pause", StreamId::Input, 6, r#""vk":16"#, r#""vk":17"#)?;
    assert!(matches!(error, PackageError::GateViolation {
        gate: 3, stream: StreamId::Input, row: 5, reason: "a press stays open across a pause boundary",
    }), "{error}");
    let error = corrupted("gate3-stop", StreamId::Input, 8, r#""vk":65"#, r#""vk":66"#)?;
    assert!(matches!(error, PackageError::GateViolation {
        gate: 3, stream: StreamId::Input, row: 7, reason: "a press has no release",
    }), "{error}");
    Ok(())
}

/// Gate 4: an input action row and a frames slot inside the pause interval.
#[test]
fn gate_4_pause() -> TestResult {
    let error = corrupted("gate4-input", StreamId::Input, 7, r#""recv_t_us":350"#, r#""recv_t_us":250"#)?;
    assert!(matches!(error, PackageError::GateViolation {
        gate: 4, stream: StreamId::Input, row: 7, reason: "an input row inside a pause interval",
    }), "{error}");
    let error = corrupted("gate4-frames", StreamId::Frames, 4, r#""pts_us":300"#, r#""pts_us":250"#)?;
    assert!(matches!(error, PackageError::GateViolation {
        gate: 4, stream: StreamId::Frames, row: 4, reason: "a frames row for a paused slot",
    }), "{error}");
    Ok(())
}

/// Capability-probe failures are diagnostic metadata, including on a package
/// without video. They round-trip without changing its gate/disposition result.
#[test]
fn encoder_negotiation_history() -> TestResult {
    use super::manifest::{EncoderAttempt, EncoderNegotiation, EncoderStrategy};
    let scratch = Scratch::new("encoder-negotiation")?;
    synthetic_attempt(&scratch.0)?;
    PackageReader::open(&scratch.0)?.validate_gates()?;
    let path = scratch.0.join("manifest.json");
    let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(&path)?)?;
    // Older v6 manifests have no negotiation block.
    assert!(manifest.encoder_negotiation.is_none());
    let mut history = EncoderNegotiation::default();
    let failure = EncoderAttempt {
        name: Some("Hardware H.264".into()), software: false,
        source: [3200, 2000], size: [3200, 2000], fps: 30,
        strategy: EncoderStrategy::Full, type_index: None, qualified: false,
        cause: Some("Negotiate H.264 output".into()), native_code: Some(0xC00D36B4_u32 as i32),
    };
    history.push(MonitorId(1), failure.clone());
    history.push(MonitorId(1), EncoderAttempt {
        strategy: EncoderStrategy::EncoderType, type_index: Some(2),
        qualified: true, cause: None, native_code: None, ..failure.clone()
    });
    manifest.encoder_negotiation = Some(history);
    fs::write(&path, serde_json::to_vec_pretty(&manifest)?)?;
    PackageReader::open(&scratch.0)?.validate_gates()?;
    let decoded: AttemptManifest = serde_json::from_slice(&fs::read(&path)?)?;
    let history = decoded.encoder_negotiation.as_ref().unwrap();
    assert_eq!(history.attempts[0].attempt.native_code, Some(0xC00D36B4_u32 as i32));
    assert_eq!(history.attempts[1].attempt.strategy, EncoderStrategy::EncoderType);
    assert_eq!(history.attempts[1].attempt.type_index, Some(2));
    assert!(history.attempts[1].attempt.qualified);
    assert_eq!(decoded.capture, manifest.capture);
    let mut history = decoded.encoder_negotiation.unwrap();
    // Repeated topology selections cannot grow diagnostic memory indefinitely.
    for _ in 0..4095 { history.push(MonitorId(1), failure.clone()); }
    assert_eq!(history.attempts.len(), 4096);
    assert_eq!(history.omitted, 1);
    assert!(history.attempts[1].attempt.qualified);
    Ok(())
}

#[test]
fn complete_reader_accepts_frames_in_segment_order_two_four_three() -> TestResult {
    let scratch = Scratch::new("repair-segment-order")?;
    complete_attempt(&scratch.0)?;
    let path = scratch.0.join("manifest.json");
    let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(&path)?)?;
    let segments = &mut manifest.monitor_video[0].segments;
    let mut later = segments.pop().unwrap();
    let mut first = segments.pop().unwrap();
    let media = |id| scratch.0.join(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(id) }.relative_uri());
    fs::rename(media(2), media(3))?;
    fs::rename(media(1), media(2))?;
    fs::copy(media(2), media(4))?;
    first.segment = SegmentId(2);
    first.frame_count = 1;
    first.local_end_100ns = 500;
    let mut second = first.clone();
    second.segment = SegmentId(4);
    second.common_start_us = SessionTimeUs(150);
    later.segment = SegmentId(3);
    segments.extend([first, later, second]);
    fs::write(path, serde_json::to_vec(&manifest)?)?;

    let frames = scratch.0.join(journal_file(StreamId::Frames));
    let mut rows = fs::read_to_string(&frames)?.lines().map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    for (row, segment) in rows[1..].iter_mut().zip([2, 4, 3]) {
        row["segment"] = json!(segment);
        row["frame_in_segment"] = json!(0);
        row["pts_100ns"] = json!(0);
    }
    fs::write(frames, rows.iter().map(|row| row.to_string()+"\n").collect::<String>())?;
    let retained = cleanup_video_fixture(&scratch.0, manifest)?;
    assert_eq!(retained[0].segments.iter().map(|segment| segment.segment.0).collect::<Vec<_>>(), [2, 3, 4]);
    assert!([2, 3, 4].into_iter().all(|id| media(id).is_file()));
    PackageReader::open(&scratch.0)?.validate_gates()?;
    Ok(())
}

/// One logical slot can retain two physical samples separated by a forbidden
/// interval. Legacy readers must not silently interpret only half the mapping.
#[test]
fn repaired_fragments_count_physical_samples_separately_and_require_v7() -> TestResult {
    let scratch = Scratch::new("repair-fragments")?;
    complete_attempt(&scratch.0)?;
    let manifest_path = scratch.0.join("manifest.json");
    let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let path = scratch.0.join(journal_file(StreamId::Frames));
    let mut rows = fs::read_to_string(&path)?.lines().map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let first = &mut rows[1];
    for key in ["segment", "frame_in_segment", "pts_100ns", "duration_100ns"] { first.as_object_mut().unwrap().remove(key); }
    first["media_fragments"] = json!([
        {"segment":1,"frame_in_segment":0,"pts_100ns":0,"duration_100ns":200},
        {"segment":1,"frame_in_segment":1,"pts_100ns":300,"duration_100ns":200}
    ]);
    rows[2]["frame_in_segment"] = json!(2);
    fs::write(&path, rows.iter().map(|row| row.to_string()+"\n").collect::<String>())?;
    manifest.monitor_video[0].segments[0].frame_count = 3;
    manifest.monitor_video[0].repaired_samples = Some(4);
    manifest.approval_revision = Some(12);
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    PackageReader::open(&scratch.0)?.validate_gates()?;
    manifest.version = 6;
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    assert!(PackageReader::open(&scratch.0).is_err());
    manifest.version = MANIFEST_VERSION;
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    rows[1]["media_fragments"][1]["pts_100ns"] = json!(100);
    fs::write(&path, rows.iter().map(|row| row.to_string()+"\n").collect::<String>())?;
    assert!(PackageReader::open(&scratch.0)?.validate_gates().is_err(), "overlapping fragments must fail");
    Ok(())
}

#[test]
fn strict_repair_scan_accepts_a_lawful_zero_slot_monitor() -> TestResult {
    let scratch = Scratch::new("repair-empty-slots")?;
    complete_attempt(&scratch.0)?;
    let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
    fs::remove_file(scratch.0.join(journal_file(StreamId::Frames)))?;
    let summary = journal(&scratch.0, StreamId::Frames, |_| Ok(()), Vec::new())?;
    manifest.streams.insert(StreamId::Frames, summary);
    let video = &mut manifest.monitor_video[0];
    video.slots = 0; video.encoded = 0; video.repaired_samples = Some(0);
    video.segments.clear(); video.counters = Default::default();
    PackageReader::for_repair(&scratch.0, manifest).validate_gates()?;
    Ok(())
}

/// Exercise the final production phases in order: fully read references, then
/// sweep files. A failed proof must never be treated as an empty reference set.
fn cleanup_video_fixture(root: &Path, manifest: AttemptManifest) -> TestResult<Vec<super::manifest::MonitorVideo>> {
    let mut video: Vec<super::manifest::MonitorVideo> = serde_json::from_value(serde_json::to_value(&manifest.monitor_video)?)?;
    let layout = super::owner::AttemptLayout::new(manifest.attempt_id.clone(), root.to_owned());
    PackageReader::for_repair(root, manifest).retain_referenced_video(&mut video, &|| Ok(()))?;
    super::frozen::remove_unreferenced_video(&layout, &video, &|| Ok(()))?;
    Ok(video)
}

#[test]
fn final_video_cleanup_uses_journal_references_and_removes_parts() -> TestResult {
    let scratch = Scratch::new("final-video-cleanup")?;
    complete_attempt(&scratch.0)?;
    let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
    let canonical = scratch.0.join("raw/video/m1/seg_000001.mp4");
    let bytes = fs::read(&canonical)?;
    let part = canonical.with_extension("mp4.part");
    fs::write(&part, b"unfinished")?;
    let orphan = scratch.0.join("raw/video/m1/seg_000003.mp4");
    fs::write(&orphan, &bytes)?;
    let mut stale = serde_json::to_value(&manifest.monitor_video[0].segments[0])?;
    stale["segment"] = json!(3);
    manifest.monitor_video[0].segments.push(serde_json::from_value(stale)?);
    let video = cleanup_video_fixture(&scratch.0, manifest)?;
    assert_eq!(video[0].segments.len(), 2);
    assert_eq!(fs::read(canonical)?, bytes);
    assert!(!part.exists());
    assert!(!orphan.exists());
    Ok(())
}

#[test]
fn final_video_cleanup_preserves_fragment_references() -> TestResult {
    let scratch = Scratch::new("final-video-fragments")?;
    complete_attempt(&scratch.0)?;
    let path = scratch.0.join(journal_file(StreamId::Frames));
    let mut output = String::new();
    for line in fs::read_to_string(&path)?.lines() {
        let mut row: serde_json::Value = serde_json::from_str(line)?;
        if row["encoded"] == true {
            let object = row.as_object_mut().unwrap();
            let mut fragment = serde_json::Map::new();
            for key in ["segment", "frame_in_segment", "pts_100ns", "duration_100ns"] {
                fragment.insert(key.into(), object.remove(key).unwrap());
            }
            object.insert("media_fragments".into(), json!([fragment]));
        }
        output.push_str(&serde_json::to_string(&row)?);
        output.push('\n');
    }
    fs::write(path, output)?;
    let manifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
    let video = cleanup_video_fixture(&scratch.0, manifest)?;
    assert_eq!(video[0].segments.len(), 2);
    assert!(scratch.0.join("raw/video/m1/seg_000001.mp4").is_file());
    assert!(scratch.0.join("raw/video/m1/seg_000002.mp4").is_file());
    Ok(())
}

#[test]
fn final_video_cleanup_never_deletes_without_complete_valid_reference_evidence() -> TestResult {
    for defect in ["missing-summary", "missing-descriptor", "missing-file", "bad-extent", "truncated-journal", "unknown-frame-kind", "service-with-frame"] {
        let scratch = Scratch::new(&format!("final-video-guard-{defect}"))?;
        complete_attempt(&scratch.0)?;
        let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
        let orphan = scratch.0.join("raw/video/m1/seg_000003.mp4");
        fs::write(&orphan, b"keep unless all references are proven")?;
        let referenced = scratch.0.join("raw/video/m1/seg_000001.mp4");
        match defect {
            "missing-summary" => { manifest.streams.remove(&StreamId::Frames); },
            "missing-descriptor" => { manifest.monitor_video[0].segments.remove(0); },
            "missing-file" => fs::remove_file(&referenced)?,
            "bad-extent" => fs::write(&referenced, b"x")?,
            "truncated-journal" => {
                let path = scratch.0.join(journal_file(StreamId::Frames));
                let mut bytes = fs::read(&path)?;
                bytes.pop();
                fs::write(path, bytes)?;
            },
            "unknown-frame-kind" | "service-with-frame" => {
                let path = scratch.0.join(journal_file(StreamId::Frames));
                let mut lines: Vec<serde_json::Value> = fs::read_to_string(&path)?.lines()
                    .map(serde_json::from_str).collect::<Result<_, _>>()?;
                lines[1]["kind"] = json!(if defect == "unknown-frame-kind" { "unknown" } else { "health" });
                fs::write(path, lines.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?.join("\n") + "\n")?;
            },
            _ => unreachable!(),
        }
        assert!(cleanup_video_fixture(&scratch.0, manifest).is_err(), "{defect}");
        assert_eq!(fs::read(&orphan)?, b"keep unless all references are proven", "{defect}");
    }
    Ok(())
}

#[test]
fn final_video_cleanup_does_not_remove_unknown_or_referenced_physical_entries() -> TestResult {
    let scratch = Scratch::new("final-video-unknown-name")?;
    complete_attempt(&scratch.0)?;
    let manifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
    let unknown = scratch.0.join("raw/video/m1/unknown.mp4");
    let referenced = scratch.0.join("raw/video/m1/seg_000001.mp4");
    let original = fs::read(&referenced)?;
    fs::write(&unknown, b"unknown")?;
    fs::write(scratch.0.join("raw/video/m1/seg_000003.mp4"), b"proven orphan")?;
    assert!(cleanup_video_fixture(&scratch.0, manifest).is_err());
    assert_eq!(fs::read(unknown)?, b"unknown");
    assert_eq!(fs::read(referenced)?, original);
    // Removal is not an all-files transaction: an already proven orphan may
    // have been removed before encountering the unknown physical entry.
    Ok(())
}
