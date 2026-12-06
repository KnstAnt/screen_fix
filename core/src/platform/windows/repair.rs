//! Post-capture staging. Originals remain intact until the final accepted
//! revision has been repaired and checked by the package owner.
use crate::package::diagnostics::cause::technical_error;

use std::{fs, io, path::Path};
use serde::{Deserialize, Serialize};
use crate::{package::{ArtifactKind, metadata::{MediaFragment, MonitorVideo, SegmentSummary, SelectedSourceKind},
    revocation::{history::History, mapping::Mapping, rows::Rows, timeline::{Bounds, Span}}},
    protocol::{AdmissionEpoch, FrameId, GeometryEpoch, MonitorId, SegmentId, SessionTimeUs, StreamId, UncertaintyUs}};
use super::{controller::WorkerSession, repair_video::{self, Piece, Pictures}, mp4};

// Gate 2 bounds both endpoints independently. One extra 100 ns also covers
// joining adjacent samples whose separately rounded duration leaves one tick.
const REPAIR_GUARD_100NS: i64 = mp4::TIMING_TOLERANCE_100NS as i64 + 1;

#[derive(Deserialize, Serialize)]
struct Frame {
    seq: u64, monitor: MonitorId, encoded: bool, segment: Option<SegmentId>,
    frame_in_segment: Option<u64>, pts_100ns: Option<i64>, duration_100ns: Option<i64>,
    admission_epoch: AdmissionEpoch, frame_id: Option<FrameId>, geometry_version: Option<GeometryEpoch>,
    capture_source: Option<SelectedSourceKind>, approval_generation: Option<u64>,
    source_t_us: Option<SessionTimeUs>, source_uncertainty_us: Option<UncertaintyUs>, capture_recv_t_us: Option<SessionTimeUs>,
}
fn invalid() -> io::Error { technical_error(io::ErrorKind::Other, "Invalid frozen video provenance for repair") }
fn path(root: &Path, kind: ArtifactKind) -> std::path::PathBuf {
    // ArtifactKind provides the established raw-relative file names.
    root.join(kind.relative_uri())
}

/// Latest time whose eligibility a live segment evaluation needs. A finite
/// evidence fence that has not reached it is pending, not a negative decision.
pub(super) fn required_fence(root: &Path, video: &MonitorVideo, check: &dyn Fn() -> io::Result<()>) -> io::Result<SessionTimeUs> {
    let mut through = SessionTimeUs(0);
    for segment in &video.segments {
        let count = usize::try_from(segment.frame_count).map_err(|_| invalid())?;
        let container = repair_video::container_bounds(&path(root, ArtifactKind::VideoSegment {
            monitor: video.monitor, segment: segment.segment }), count, check)?;
        let mut rows = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Frames)))?;
        let mut seen = 0;
        while let Some(row) = rows.next(check)? {
            let frame: Frame = serde_json::from_value(row).map_err(io::Error::other)?;
            if !frame.encoded || frame.segment != Some(segment.segment) { continue; }
            if frame.frame_in_segment != Some(seen as u64) { return Err(invalid()); }
            let bounds = container.get(seen).ok_or_else(invalid)?;
            let (start, end) = display(&frame, segment)?;
            let base = segment.common_start_us.0.checked_mul(10).ok_or_else(invalid)?;
            through = through.max(display_span(start.min(base.checked_add(bounds.0).ok_or_else(invalid)?),
                end.max(base.checked_add(bounds.1).ok_or_else(invalid)?), REPAIR_GUARD_100NS)?.end);
            let capture = capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?;
            through = through.max(SessionTimeUs(capture.latest.0.checked_add(1).ok_or_else(invalid)?));
            seen += 1;
        }
        if seen != count { return Err(invalid()); }
    }
    Ok(through)
}

pub(super) fn withdraw_invalid_captures(root: &Path, history: &mut History,
    check: &dyn Fn() -> io::Result<()>, mut emit: impl FnMut(FrameId) -> io::Result<()>) -> io::Result<()> {
    let mut rows = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Frames)))?;
    while let Some(row) = rows.next(check)? {
        let frame: Frame = serde_json::from_value(row).map_err(io::Error::other)?;
        if !frame.encoded || frame.capture_source != Some(SelectedSourceKind::Ordinary) { continue; }
        if !history.permits_capture(frame.admission_epoch.0, SelectedSourceKind::Ordinary,
            capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?, check)? {
            emit(frame.frame_id.ok_or_else(invalid)?)?;
        }
    }
    Ok(())
}

#[path = "repair_groups.rs"]
mod groups;

pub(super) fn stage_video(root: &Path, stage: &Path, video: &mut [MonitorVideo], history: &mut History,
    mapping: &mut Mapping, worker: &WorkerSession, reserved: &[MonitorVideo], withdrawals: &Path) -> io::Result<()> {
    let _apartment = super::com_apartment().map_err(|error| io::Error::other(error.to_error(super::FailureComponent::Video)))?;
    let _runtime = super::mf::Runtime::initialize().map_err(|error| io::Error::other(error.to_error(super::FailureComponent::Video)))?;
    let check = || worker.check_media_repair();
    let mut groups = groups::FrameGroups::build(root, stage, if root == withdrawals { "final_global" } else { "live_bundle" }, &check)?;
    for monitor in video {
        check()?;
        fs::create_dir_all(stage.join(ArtifactKind::video_dir(monitor.monitor)))?;
        let originals = std::mem::take(&mut monitor.segments);
        let reserved_id = reserved.iter().find(|item| item.monitor == monitor.monitor)
            .into_iter().flat_map(|item| &item.segments).map(|segment| segment.segment.0).max().unwrap_or(0);
        let mut next_id = originals.iter().map(|segment| segment.segment.0).max().unwrap_or(0).max(reserved_id);
        for original in originals {
            check()?;
            let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
            let frames = groups.segment(monitor.monitor, &original, &check)?;
            let expected = frames.iter().map(|frame| Ok((frame.pts_100ns.ok_or_else(invalid)?,
                frame.duration_100ns.filter(|duration| *duration > 0).ok_or_else(invalid)?))).collect::<io::Result<Vec<_>>>()?;
            let original_path = path(root, ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: original.segment });
            let container = repair_video::container_bounds(&original_path, frames.len(), &check)?;
            let mut kept = Vec::with_capacity(frames.len());
            for (frame, bounds) in frames.iter().zip(container) {
                kept.push(if frame.capture_source == Some(SelectedSourceKind::Ordinary)
                    && super::live_repair::image_withdrawn(withdrawals, frame.frame_id.ok_or_else(invalid)?)? {
                    None
                } else { retained(frame, &original, bounds, history, &check)? });
            }
            if kept.iter().all(Option::is_some) {
                copy_unchanged(&original_path, &path(stage, ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: original.segment }), &check)?;
                monitor.segments.push(original);
                continue;
            }
            for frame in &frames { mapping.withdraw(frame.seq)?; }
            if kept.iter().all(Option::is_none) { continue; }
            let mut pictures = Pictures::open(&original_path, &expected, original.geometry.video_size).map_err(video_error)?;
            // Every source sample belongs to at most one run. Parts and timing
            // metadata together stay O(N), with N the source segment capacity.
            let mut pending = Vec::new();
            let mut run: Vec<(usize, Piece)> = Vec::new();
            let mut run_start = 0_i64;
            for (index, kept) in kept.into_iter().enumerate() {
                let Some((start, end)) = kept else { continue; };
                let contiguous = if let Some((previous, last)) = run.last() {
                    let previous_start = run_start.checked_add(last.pts).ok_or_else(invalid)?;
                    let previous_end = previous_start.checked_add(last.duration).ok_or_else(invalid)?;
                    *previous + 1 == index && joins(previous_end, start)
                        && allows_display(&frames[*previous], previous_start, start, REPAIR_GUARD_100NS, history, &check)?
                } else { true };
                if !run.is_empty() && (!contiguous || run.len() as u64 == encoding.capacity.segment_pictures) {
                    pending.push(stage_run(&mut pictures, std::mem::take(&mut run), run_start,
                        &original, stage, &mut next_id, worker)?);
                }
                if run.is_empty() {
                    run_start = start.div_euclid(10).checked_mul(10).ok_or_else(invalid)?;
                } else if let Some((_, last)) = run.last_mut() {
                    // Preserve each original PTS. This only closes a <=100 ns
                    // representation gap, and never an excluded source sample.
                    let previous_start = run_start.checked_add(last.pts).ok_or_else(invalid)?;
                    last.duration = start.checked_sub(previous_start).ok_or_else(invalid)?;
                }
                run.push((index, Piece { source_index: index as u64, pts: start.checked_sub(run_start).ok_or_else(invalid)?,
                    duration: end.checked_sub(start).ok_or_else(invalid)? }));
            }
            if !run.is_empty() {
                pending.push(stage_run(&mut pictures, run, run_start, &original, stage, &mut next_id, worker)?);
            }
            pictures.finish(worker).map_err(video_error)?;
            drop(pictures);
            // No source decoder/cache or encoder coexists with gate 2.
            for run in pending {
                publish_run(run, &frames, &original, &mut monitor.segments, mapping, history, worker)?;
            }
        }
        monitor.segments.sort_by_key(|segment| segment.segment);
        monitor.repaired_samples = Some(monitor.segments.iter().try_fold(0_u64, |sum, segment|
            sum.checked_add(segment.frame_count).ok_or_else(invalid))?);
    }
    groups.finish(&check)?;
    check()
}
fn display(frame: &Frame, segment: &SegmentSummary) -> io::Result<(i64, i64)> {
    let start = segment.common_start_us.0.checked_mul(10).and_then(|start| start.checked_add(frame.pts_100ns?)).ok_or_else(invalid)?;
    let end = start.checked_add(frame.duration_100ns.filter(|duration| *duration > 0).ok_or_else(invalid)?).ok_or_else(invalid)?;
    Ok((start, end))
}
pub(super) fn video_error(error: super::ProbeError) -> io::Error {
    io::Error::other(error.to_error(super::FailureComponent::Video))
}
fn joins(end: i64, start: i64) -> bool { start.checked_sub(end).is_some_and(|gap| (0..=1).contains(&gap)) }
fn display_span(start: i64, end: i64, guard: i64) -> io::Result<Span> {
    if start >= end || guard < 0 { return Err(invalid()); }
    let start = start.checked_sub(guard).ok_or_else(invalid)?.div_euclid(10);
    let end = end.checked_add(guard).and_then(|end| end.checked_add(9)).ok_or_else(invalid)?.div_euclid(10);
    Span::new(SessionTimeUs(start), SessionTimeUs(end)).ok_or_else(invalid)
}
fn allows_display(frame: &Frame, start: i64, end: i64, guard: i64, history: &mut History,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
    let span = display_span(start, end, guard)?;
    let mut allowed = false;
    history.fragments(frame.admission_epoch.0, frame.capture_source.ok_or_else(invalid)?, span,
        |part| { allowed |= part == span; Ok(()) }, check)?;
    Ok(allowed)
}
fn retained(frame: &Frame, segment: &SegmentSummary, container: (i64, i64), history: &mut History,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<(i64, i64)>> {
    check()?;
    let source = frame.capture_source.ok_or_else(invalid)?;
    if frame.approval_generation.is_none_or(|generation| generation == 0) || frame.frame_id.is_none()
        || frame.capture_recv_t_us.is_none() || frame.geometry_version.is_none() { return Err(invalid()); }
    let capture = capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?;
    if !history.permits_capture(frame.admission_epoch.0, source, capture, check)? { return Ok(None); }
    let (start, end) = display(frame, segment)?;
    let origin = segment.common_start_us.0.checked_mul(10).ok_or_else(invalid)?;
    let actual_start = origin.checked_add(container.0).ok_or_else(invalid)?;
    let actual_end = origin.checked_add(container.1).ok_or_else(invalid)?;
    // Whole-frame rejection, including any boundary uncertainty. Never trim
    // or split a doubtful picture into supposedly safe pieces.
    Ok(allows_display(frame, start.min(actual_start), end.max(actual_end), REPAIR_GUARD_100NS,
        history, check)?.then_some((start, end)))
}
pub(super) fn capture_bounds(source: SessionTimeUs, uncertainty: Option<UncertaintyUs>) -> io::Result<Bounds> {
    let uncertainty = uncertainty.map_or(0, |value| value.0);
    let uncertainty = i64::try_from(uncertainty).map_err(|_| invalid())?;
    Bounds::new(SessionTimeUs(source.0.checked_sub(uncertainty).ok_or_else(invalid)?),
        SessionTimeUs(source.0.checked_add(uncertainty).ok_or_else(invalid)?)).ok_or_else(invalid)
}
struct PendingRun {
    part: mp4::SegmentToVerify,
    run: Vec<(usize, Piece)>,
    start: i64,
    output: std::path::PathBuf,
}
fn stage_run(pictures: &mut Pictures<'_>, run: Vec<(usize, Piece)>, start: i64, original: &SegmentSummary,
    stage: &Path, next_id: &mut u32, worker: &WorkerSession) -> io::Result<PendingRun> {
    worker.check_media_repair()?;
    let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
    *next_id = next_id.checked_add(1).ok_or_else(invalid)?;
    let segment = SegmentId(*next_id);
    let pieces = run.iter().map(|(_, piece)| *piece).collect::<Vec<_>>();
    let output = path(stage, ArtifactKind::VideoSegment { monitor: original.monitor, segment });
    let part = repair_video::encode_run(pictures, &pieces, &output, segment, encoding.fps,
        encoding.capacity.segment_pictures, worker).map_err(video_error)?;
    Ok(PendingRun { part, run, start, output })
}
#[allow(clippy::too_many_arguments)]
fn publish_run(pending: PendingRun, frames: &[Frame], original: &SegmentSummary,
    summaries: &mut Vec<SegmentSummary>, mapping: &mut Mapping, history: &mut History, worker: &WorkerSession) -> io::Result<()> {
    let PendingRun { part, run, start, output } = pending;
    let segment = part.segment;
    let first = &frames[run.first().ok_or_else(invalid)?.0];
    let mut encoding = original.encoding.clone().ok_or_else(invalid)?;
    let published = part.publish(None, &|| worker.media_repair_deadline()).map_err(video_error)?
        .ok_or_else(|| technical_error(io::ErrorKind::Other, "Repair verification was interrupted"))?;
    let check = || worker.check_media_repair();
    let bounds = repair_video::container_bounds(&output, run.len(), &check)?;
    if published.timing.len() != run.len() { return Err(invalid()); }
    for (index, (source, _)) in run.iter().enumerate() {
        let (pts, duration) = published.timing[index];
        let end = pts.checked_add(duration).ok_or_else(invalid)?;
        let from = start.checked_add(pts.min(bounds[index].0)).ok_or_else(invalid)?;
        let through = start.checked_add(end.max(bounds[index].1)).ok_or_else(invalid)?;
        if !allows_display(&frames[*source], from, through, 0, history, &check)? {
            return Err(technical_error(io::ErrorKind::Other, "Repair output escaped its authorized display interval"));
        }
    }
    let format = super::gpu::VideoFormat { source: original.geometry.video_size, content: original.geometry.video_size,
        encoded: original.geometry.video_size, fps: encoding.fps };
    encoding.software = true; encoding.configured_peak_bitrate = format.bitrate(); encoding.configured_mean_bitrate = format.mean_bitrate();
    encoding.first_frame = first.frame_id.ok_or_else(invalid)?; encoding.first_geometry = first.geometry_version.ok_or_else(invalid)?;
    for (index, (source, _)) in run.iter().enumerate() {
        let (pts, duration) = published.timing[index];
        mapping.append(frames[*source].seq, MediaFragment { segment, frame_in_segment: index as u64,
            pts_100ns: pts, duration_100ns: duration })?;
    }
    summaries.push(SegmentSummary { monitor: original.monitor, segment, frame_count: run.len() as u64,
        common_start_us: SessionTimeUs(start.div_euclid(10)), local_end_100ns: published.local_end_100ns,
        published_bytes: Some(published.bytes), geometry: original.geometry.clone(), encoding: Some(encoding) });
    Ok(())
}
pub(super) fn copy_unchanged(from: &Path, to: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    check()?;
    if to.exists() { return Err(technical_error(io::ErrorKind::Other, "Repair output already exists")); }
    if fs::hard_link(from, to).is_err() { fs::copy(from, to)?; }
    check()
}

pub(super) fn stage_frames(root: &Path, stage: &Path, video: &mut [MonitorVideo], mapping: &mut Mapping,
    history: &mut History, worker: &WorkerSession) -> io::Result<()> {
    use crate::package::revocation::rows::Writer;
    let check = || worker.check_media_repair();
    reset_frame_counts(video);
    let mut rows = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Frames)))?;
    let mut writer = Writer::create(&path(stage, ArtifactKind::Journal(StreamId::Frames)))?;
    while let Some(mut row) = rows.next(&check)? {
        let seq = row["seq"].as_u64().ok_or_else(invalid)?;
        let mut withdrawn = false;
        if let Some(fragments) = mapping.get(seq)? {
            for field in ["segment", "frame_in_segment", "pts_100ns", "duration_100ns"] { row.as_object_mut().ok_or_else(invalid)?.remove(field); }
            withdrawn = fragments.is_empty();
            if fragments.len() == 1 {
                let part = &fragments[0];
                row["segment"] = serde_json::to_value(part.segment).map_err(io::Error::other)?;
                row["frame_in_segment"] = part.frame_in_segment.into();
                row["pts_100ns"] = part.pts_100ns.into();
                row["duration_100ns"] = part.duration_100ns.into();
                row.as_object_mut().ok_or_else(invalid)?.remove("media_fragments");
            } else if !withdrawn { return Err(invalid()); }
        } else if row["encoded"] == false && !row["frame_id"].is_null() {
            let frame: Frame = serde_json::from_value(row.clone()).map_err(io::Error::other)?;
            let source = frame.capture_source.ok_or_else(invalid)?;
            withdrawn = !history.permits_capture(frame.admission_epoch.0, source,
                capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?, &check)?;
        }
        if withdrawn {
            withdraw_frame(&mut row)?;
        }
        count_frame(&row, video)?;
        writer.row(&row)?;
    }
    for monitor in video { monitor.close_interval(); }
    writer.finish(&check)
}

pub(super) fn reset_frame_counts(video: &mut [MonitorVideo]) {
    for monitor in video.iter_mut() {
        monitor.encoded = 0; monitor.approval_suppressed = 0;
        monitor.counters.indexed_encoded = 0; monitor.counters.missing_by_reason.clear();
        monitor.counters.repeated = 0; monitor.counters.changed_frame_arrived_late = 0;
        monitor.intervals_without_video = 0; monitor.short_intervals_without_video = 0; monitor.open_interval = None;
    }
}
pub(super) fn count_frame(row: &serde_json::Value, video: &mut [MonitorVideo]) -> io::Result<()> {
    use crate::package::metadata::MissingVideoSlot;
    let id: MonitorId = serde_json::from_value(row["monitor"].clone()).map_err(io::Error::other)?;
    let monitor = video.iter_mut().find(|monitor| monitor.monitor == id).ok_or_else(invalid)?;
    let encoded = row["encoded"].as_bool().ok_or_else(invalid)?;
    let reason: Option<MissingVideoSlot> = serde_json::from_value(row["reason"].clone()).map_err(io::Error::other)?;
    if let Some(reason) = reason {
        *monitor.counters.missing_by_reason.entry(reason).or_default() += 1;
        monitor.approval_suppressed += u64::from(reason == MissingVideoSlot::ApprovalSuppressed);
    } else if encoded {
        monitor.encoded += 1; monitor.counters.indexed_encoded += 1;
        monitor.counters.repeated += u64::from(row["repeated"] == true);
        monitor.counters.changed_frame_arrived_late += u64::from(row["late"] == true);
    }
    let epoch: AdmissionEpoch = serde_json::from_value(row["admission_epoch"].clone()).map_err(io::Error::other)?;
    let pts = SessionTimeUs(row["pts_us"].as_i64().ok_or_else(invalid)?);
    let present = reason.is_none_or(|reason| !matches!(reason, MissingVideoSlot::MonitorMissing | MissingVideoSlot::ApprovalSuppressed));
    let grace = row["decision_grace_us"].as_u64().and_then(|value| i64::try_from(value).ok()).ok_or_else(invalid)?;
    monitor.note_interval(epoch, present, encoded, pts, grace);
    Ok(())
}
pub(super) fn withdraw_frame(row: &mut serde_json::Value) -> io::Result<()> {
    use serde_json::json;
    row["encoded"] = json!(false); row["reason"] = json!("approval_suppressed");
    for field in ["segment", "frame_in_segment", "pts_100ns", "duration_100ns", "media_fragments", "obs_id", "frame_id",
            "approval_generation", "capture_source", "source_uncertainty_us", "source_t_us", "capture_recv_t_us",
        "geometry_version", "geometry", "repeated", "change", "late"] { row.as_object_mut().ok_or_else(invalid)?.remove(field); }
    Ok(())
}


/// Reconcile the before and seen occurrences independently. Equal digest bytes
/// remain if either allowed occurrence references them.
pub(super) fn stage_stills(root: &Path, stage: &Path, history: &mut History, worker: &WorkerSession)
    -> io::Result<ImageDecisions> {
    use serde_json::json;
    use crate::package::revocation::rows::Writer;
    let check = || worker.check_media_repair();
    let mut rows = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Stills)))?;
    let mut writer = Writer::create(&path(stage, ArtifactKind::Journal(StreamId::Stills)))?;
    let decisions = ImageDecisions::create(&stage.join("work/image_states"))?;
    while let Some(mut row) = rows.next(&check)? {
        let kind = row["kind"].as_str().unwrap_or("");
        if kind == "still" || kind == "still_dropped" {
            let epoch = row["admission_epoch"].as_u64().ok_or_else(invalid)?;
            let before_file = row["file"].as_str().map(str::to_owned);
            let seen_file = row["seen_file"].as_str().map(str::to_owned).or_else(||
                (row["seen_outcome"]["kind"] == "saved").then(|| before_file.clone()).flatten());
            let mut retain = |field: &str, file: &Option<String>| -> io::Result<bool> {
                if file.is_none() { return Ok(false); }
                let frame = &row[field];
                let source: SelectedSourceKind = serde_json::from_value(frame["capture_source"].clone()).map_err(io::Error::other)?;
                if frame["approval_generation"].as_u64().is_none_or(|generation| generation == 0)
                    || frame["id"].is_null() || frame["recv_t_us"].as_i64().is_none() { return Err(invalid()); }
                if super::live_repair::image_withdrawn(root,
                    serde_json::from_value(frame["id"].clone()).map_err(io::Error::other)?)? { return Ok(false); }
                let uncertainty = serde_json::from_value(frame["source_uncertainty_us"].clone()).map_err(io::Error::other)?;
                history.permits_capture(epoch, source, capture_bounds(SessionTimeUs(frame["source_t_us"].as_i64().ok_or_else(invalid)?), uncertainty)?, &check)
            };
            let before_allowed = retain("frame", &before_file)?;
            let seen_allowed = retain("seen_frame", &seen_file)?;
            if before_file.is_some() && !before_allowed {
                decisions.record(&format!("raw/{}", before_file.as_deref().ok_or_else(invalid)?), false)?;
                row["kind"] = json!("still_dropped"); row["reason"] = json!("approval_revoked");
                row["outcome"] = json!({"kind":"dropped", "reason":"approval_revoked"});
                for field in ["file", "frame", "frame_obs_id", "source_t_us", "width", "height", "settled_confirmed_t_us"] { row[field] = serde_json::Value::Null; }
            }
            if seen_file.is_some() && !seen_allowed {
                decisions.record(&format!("raw/{}", seen_file.as_deref().ok_or_else(invalid)?), false)?;
                row.as_object_mut().ok_or_else(invalid)?.remove("seen_file");
                row["seen_frame"] = serde_json::Value::Null; row["seen_obs_id"] = serde_json::Value::Null;
                row["seen_outcome"] = json!({"kind":"dropped", "reason":"approval_revoked"});
            } else if seen_allowed && !before_allowed {
                row["seen_file"] = json!(seen_file);
            }
            if before_allowed { decisions.record(&format!("raw/{}", before_file.ok_or_else(invalid)?), true)?; }
            if seen_allowed { decisions.record(&format!("raw/{}", seen_file.ok_or_else(invalid)?), true)?; }
        }
        writer.row(&row)?;
    }
    writer.finish(&check)?;
    Ok(decisions)
}

struct Staged {
    root: std::path::PathBuf,
    video: Vec<MonitorVideo>,
    streams: std::collections::BTreeMap<StreamId, crate::package::journal::StreamSummary>,
    images: Vec<crate::package::metadata::ImageFile>,
    image_decisions: ImageDecisions,
}
fn stage_revision(root: &Path, directory: &Path, video: &[MonitorVideo],
    streams: &std::collections::BTreeMap<StreamId, crate::package::journal::StreamSummary>,
    metadata: &crate::package::metadata::MetadataOwner, history: &mut History, worker: &WorkerSession,
    source_images: &[crate::package::metadata::ImageFile], reserved: &[MonitorVideo]) -> io::Result<Staged> {
    use crate::package::revocation::rows;
    let check = || worker.check_media_repair();
    check()?;
    for child in ["raw/video", "raw/images", "raw/cursors", "work"] { fs::create_dir_all(directory.join(child))?; }
    let mut mapped = Mapping::create(&directory.join("work"))?;
    let mut staged_video = video.to_vec();
    stage_video(root, directory, &mut staged_video, history, &mut mapped, worker, reserved, root)?;
    stage_frames(root, directory, &mut staged_video, &mut mapped, history, worker)?;
    let image_decisions = stage_stills(root, directory, history, worker)?;
    image_provenance(root, history, worker, &image_decisions)?;
    let (_, cursors) = metadata.repair_images()?;
    let mut kept = Vec::new();
    for image in source_images { check()?; if !image_decisions.revoked(&image.file)? { kept.push(image.clone()); } }
    let images = kept;
    for image in images.iter().chain(&cursors) { copy_unchanged(&root.join(&image.file), &directory.join(&image.file), &check)?; }
    // A changed accepted tail is evaluated against this already-corrected
    // version. Keep its non-pixel provenance/withdrawals alongside the files.
    let proof = root.join("raw/image_provenance.jsonl");
    if proof.try_exists()? { copy_unchanged(&proof, &directory.join("raw/image_provenance.jsonl"), &check)?; }
    let withdrawals = root.join("live_repair/withdrawn_frames");
    if withdrawals.try_exists()? {
        let destination = directory.join("live_repair/withdrawn_frames");
        fs::create_dir_all(&destination)?;
        for entry in fs::read_dir(withdrawals)? {
            check()?;
            let entry = entry?;
            copy_unchanged(&entry.path(), &destination.join(entry.file_name()), &check)?;
        }
    }
    // Input focus/privacy and context enrichment retain their independent
    // certification. Media revocation does not revoke an allowed action.
    for stream in [StreamId::Input, StreamId::Context] {
        copy_unchanged(&path(root, ArtifactKind::Journal(stream)), &path(directory, ArtifactKind::Journal(stream)), &check)?;
    }
    let mut staged_streams = streams.clone();
    for stream in [StreamId::Frames, StreamId::Stills] {
        let summary = staged_streams.get(&stream).ok_or_else(invalid)?.clone();
        staged_streams.insert(stream, rows::summarize(&path(directory, ArtifactKind::Journal(stream)), stream, summary, &check)?);
    }
    metadata.validate_repair(directory, &staged_streams, &staged_video, &images, &check)?;
    check()?;
    Ok(Staged { root: directory.to_owned(), video: staged_video, streams: staged_streams, images, image_decisions })
}

/// One worker owns staging, accepted-tail reconciliation and final installation. The public
/// manifest remains Incomplete throughout every rename and cleanup operation.
pub(super) fn finish_recording(worker: &WorkerSession, metadata: &mut crate::package::metadata::MetadataOwner,
    video: &mut Vec<MonitorVideo>, streams: &mut std::collections::BTreeMap<StreamId, crate::package::journal::StreamSummary>,
    png: &mut Option<crate::package::metadata::PngCounters>, foreground: &mut Option<super::context::Foreground>,
    evidence: &mut Option<crate::package::revocation::journal::Owner<crate::package::revocation::raw::Raw>>,
    live: &mut Option<super::live_repair::Owner>) -> io::Result<()> {
    #[cfg(feature = "dev-log")]
    let _diagnostics = super::video_diagnostics::OwnerSession::start();
    use crate::package::revocation::domains::Domains;
    let png = png.as_mut().ok_or_else(|| technical_error(io::ErrorKind::Other, "Missing closed PNG owner counters"))?;
    worker.begin_repair()?;
    live.take().ok_or_else(invalid)?.finish(video, streams)?;
    let check = || worker.check_repair();
    let root = metadata.layout().root().to_owned();
    let work = root.join("repair");
    fs::create_dir(&work)?;
    let clock = worker.attempt_clock().ok_or_else(invalid)?;
    metadata.reconcile_closed_media(video, &check)?;
    let prefix = evidence.as_ref().ok_or_else(invalid)?.snapshot(&check)?;
    let normalized = prefix.normalize(clock.origin, &work.join("provisional.jsonl"), &check)?;
    let domains = Domains::build(&path(&root, ArtifactKind::Journal(StreamId::Context)), &clock, &work.join("provisional.domains"), &check)?;
    let mut provisional_history = History::build(domains, normalized.sources_checked(&work.join("provisional-source"), &check)?,
        &work.join("provisional-index"), &check)?;
    let source_images = metadata.repair_images()?.0;
    let provisional = stage_revision(&root, &work.join("provisional"), video, streams, metadata,
        &mut provisional_history, worker, &source_images, video)?;
    wait_observer_minimum(worker, &clock)?;
    // Every accepted event during preliminary repair still belongs to the
    // final history. Unhook, finish callback delivery, drain, then seal.
    foreground.as_mut().ok_or_else(invalid)?.finish()
        .map_err(|error| io::Error::other(error.to_error(super::FailureComponent::Context)))?;
    foreground.take();
    let seal = evidence.take().ok_or_else(invalid)?.seal()?;
    let final_evidence = seal.normalize(clock.origin, &root.join("raw/approval_evidence.jsonl"), &check)?;
    let revision = final_evidence.revision();
    check()?;
    let domains = Domains::build(&path(&root, ArtifactKind::Journal(StreamId::Context)), &clock, &work.join("final.domains"), &check)?;
    let mut final_history = History::build(domains, final_evidence.sources_checked(&work.join("final-source"), &check)?,
        &work.join("final-index"), &check)?;
    // The media owners and input journals are closed. Only accepted foreground
    // evidence changed during staging. Reuse verified media iff every decision
    // over these frozen inputs is identical; receipt time alone proves nothing.
    metadata.reconcile_closed_media(video, &check)?;
    let final_stage = if provisional_history.same_decisions(&mut final_history, &check)? {
        crate::devlog::devlog!("approval_repair", "action=reuse_staged revision={revision}");
        provisional
    } else {
        // Late accepted evidence corrects the current files, not originals
        // that were already repaired. Previously withdrawn frames stay gone.
        let repaired = stage_revision(&provisional.root, &work.join("final"), &provisional.video,
            &provisional.streams, metadata, &mut final_history, worker, &provisional.images, video)?;
        drop(provisional);
        fs::remove_dir_all(work.join("provisional"))?;
        repaired
    };
    drop(provisional_history);
    drop(final_history);
    final_evidence.check()?;
    let original_images = metadata.repair_images()?.0;
    let old_orphans = unreferenced_inventory(&root, &work.join("original-references"), &original_images, &check)?;
    let new_orphans = unreferenced_inventory(&final_stage.root, &work.join("final-references"), &final_stage.images, &check)?;
    // Preserve the owner's separately counted failed elevated removals; only
    // replace the inventory/reference contribution changed by this repair.
    let unreferenced = png.unreferenced_images.checked_sub(old_orphans)
        .and_then(|count| count.checked_add(new_orphans)).ok_or_else(invalid)?;
    install(&root, &final_stage, video, &metadata.repair_images()?.0, &check)?;
    final_evidence.check()?;
    let (_, cursors) = metadata.repair_images()?;
    metadata.set_image_inventory(Some(final_stage.images.clone()), Some(cursors));
    *video = final_stage.video;
    *streams = final_stage.streams;
    metadata.reconcile_closed_media(video, &check)?;
    metadata.validate_repair(&root, streams, video, &metadata.repair_images()?.0, &check)?;
    check()?;
    fs::remove_dir_all(&work)?;
    fs::remove_dir_all(root.join("live_repair"))?;
    final_evidence.check()?;
    worker.repaired(revision)?;
    metadata.set_approval_revision(revision);
    png.unreferenced_images = unreferenced;
    crate::devlog::devlog!("approval_repair", "action=committed revision={revision}");
    Ok(())
}
/// Called after normal postprocessing/staging. The fixed Stop boundary is
/// never reset by an event; shutdown/suspend checks override the minimum wait.
fn wait_observer_minimum(worker: &WorkerSession, clock: &crate::package::metadata::AttemptClock) -> io::Result<()> {
    let stop = clock.stop.ok_or_else(invalid)?;
    loop {
        worker.check_repair()?;
        let now = super::clock::qpc().map_err(video_error)?;
        if observer_minimum_elapsed(stop.qpc, now, clock.origin.qpc_frequency)? { return worker.check_repair(); }
        std::thread::park_timeout(std::time::Duration::from_millis(5));
    }
}
fn observer_minimum_elapsed(stop: crate::protocol::QpcTick, now: crate::protocol::QpcTick,
    frequency: crate::protocol::QpcFrequency) -> io::Result<bool> {
    let elapsed = i128::from(now.0) - i128::from(stop.0);
    if elapsed < 0 { return Err(technical_error(io::ErrorKind::Other, "Observer clock precedes Stop")); }
    Ok(elapsed >= i128::from(frequency.0.get()))
}
fn install(root: &Path, staged: &Staged, originals: &[MonitorVideo], original_images: &[crate::package::metadata::ImageFile],
    check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    check()?;
    for monitor in &staged.video {
        for segment in &monitor.segments {
            check()?;
            let kind = ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: segment.segment };
            let target = path(root, kind);
            if !target.exists() { fs::rename(path(&staged.root, kind), target)?; }
        }
    }
    for stream in [StreamId::Frames, StreamId::Stills] {
        super::replace_manifest(&path(&staged.root, ArtifactKind::Journal(stream)), &path(root, ArtifactKind::Journal(stream)), check)?;
    }
    // Required cleanup precedes publication; failures cannot be reclassified
    // as success. Auxiliary remnants outside the frozen inventories keep their
    // prior policy and are not guessed to be ordinary revoked files.
    for monitor in originals {
        for segment in &monitor.segments {
            check()?;
            if !staged.video.iter().any(|next| next.monitor == monitor.monitor && next.segments.iter().any(|next| next.segment == segment.segment)) {
                fs::remove_file(path(root, ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: segment.segment }))?;
            }
        }
    }
    for image in original_images {
        check()?;
        if !staged.images.iter().any(|next| next.file == image.file) { fs::remove_file(root.join(&image.file))?; }
    }
    for entry in fs::read_dir(&staged.image_decisions.directory)? {
        check()?;
        let name = entry?.file_name().into_string().map_err(|_| invalid())?;
        let image = format!("raw/images/{name}");
        if !staged.image_decisions.revoked(&image)? { continue; }
        for file in [root.join(&image), root.join(&image).with_extension("png.pending")] {
            match fs::remove_file(file) {
                Ok(()) => {},
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => return Err(error),
            }
        }
    }
    check()
}

/// Shared live/sealed provenance shape. Elevated legacy rows intentionally do
/// not require ordinary admission, generation, timestamp or FrameId fields.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ImageProvenance {
    pub file: String,
    pub evidence: ImageEvidence,
}
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) enum ImageEvidence {
    Ordinary { id: crate::protocol::FrameId, admission: crate::protocol::AdmissionEpoch,
        bounds: crate::package::revocation::timeline::Bounds },
    Elevated { published: bool },
}
impl ImageProvenance {
    pub fn parse(row: &serde_json::Value) -> io::Result<Self> {
        let file = row["file"].as_str().ok_or_else(invalid)?;
        let relative = crate::package::raw_relative(file).ok_or_else(invalid)?;
        if !matches!(ArtifactKind::from_journal_file(relative), Some(ArtifactKind::StillImage(_))) { return Err(invalid()); }
        let source: SelectedSourceKind = serde_json::from_value(row["capture_source"].clone()).map_err(io::Error::other)?;
        let evidence = if source == SelectedSourceKind::Elevated {
            ImageEvidence::Elevated { published: row["published"] == true }
        } else {
            if row["approval_generation"].as_u64().is_none_or(|value| value == 0) { return Err(invalid()); }
            ImageEvidence::Ordinary {
                id: serde_json::from_value(row["frame_id"].clone()).map_err(io::Error::other)?,
                admission: serde_json::from_value(row["admission_epoch"].clone()).map_err(io::Error::other)?,
                bounds: capture_bounds(SessionTimeUs(row["source_t_us"].as_i64().ok_or_else(invalid)?),
                    serde_json::from_value(row["source_uncertainty_us"].clone()).map_err(io::Error::other)?)?,
            }
        };
        Ok(Self { file: file.to_owned(), evidence })
    }
}

/// The PNG owner's durable intents cover files that never acquired a still
/// row, including a failed publication's pending file. No filename is used to
/// guess source kind or authorization.
fn image_provenance(root: &Path, history: &mut History, worker: &WorkerSession, decisions: &ImageDecisions) -> io::Result<()> {
    let proof = root.join("raw/image_provenance.jsonl");
    if !proof.exists() { return Ok(()); }
    let check = || worker.check_media_repair();
    let mut rows = Rows::open(&proof)?;
    while let Some(row) = rows.next(&check)? {
        let occurrence = ImageProvenance::parse(&row)?;
        match occurrence.evidence {
            ImageEvidence::Elevated { published: true } => decisions.record(&occurrence.file, true)?,
            ImageEvidence::Elevated { published: false } => {},
            ImageEvidence::Ordinary { id, admission, bounds } => {
                let allowed = !super::live_repair::image_withdrawn(root, id)?
                    && history.permits_capture(admission.0, SelectedSourceKind::Ordinary, bounds, &check)?;
                decisions.record(&occurrence.file, allowed)?;
            }
        }
    }
    Ok(())
}

/// Two monotonic bits per canonical digest on disk. A long history retains no
/// attempt-sized occurrence or digest set in repair memory.
pub(super) struct ImageDecisions { pub(super) directory: std::path::PathBuf }
impl ImageDecisions {
    pub(super) fn create(directory: &Path) -> io::Result<Self> {
        fs::create_dir(directory)?; Ok(Self { directory: directory.to_owned() })
    }
    fn key(&self, file: &str) -> io::Result<std::path::PathBuf> {
        let raw = crate::package::raw_relative(file).ok_or_else(invalid)?;
        if !matches!(ArtifactKind::from_journal_file(raw), Some(ArtifactKind::StillImage(_))) { return Err(invalid()); }
        Ok(self.directory.join(Path::new(file).file_name().ok_or_else(invalid)?))
    }
    fn flags(&self, file: &str) -> io::Result<u8> {
        match fs::read(self.key(file)?) {
            Ok(bytes) if bytes.len() == 1 && bytes[0] <= 3 => Ok(bytes[0]),
            Ok(_) => Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }
    pub(super) fn record(&self, file: &str, allowed: bool) -> io::Result<()> {
        let flags = self.flags(file)? | if allowed { 1 } else { 2 };
        fs::write(self.key(file)?, [flags])
    }
    pub(super) fn revoked(&self, file: &str) -> io::Result<bool> { Ok(self.flags(file)? == 2) }
}

fn unreferenced_inventory(root: &Path, work: &Path, images: &[crate::package::metadata::ImageFile],
    check: &dyn Fn() -> io::Result<()>) -> io::Result<u64> {
    let references = ImageDecisions::create(work)?;
    let mut rows = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Stills)))?;
    while let Some(row) = rows.next(check)? {
        for field in ["file", "seen_file"] {
            if let Some(file) = row[field].as_str() { references.record(&format!("raw/{file}"), true)?; }
        }
    }
    let mut count = 0_u64;
    for image in images {
        check()?;
        if references.flags(&image.file)? == 0 { count = count.checked_add(1).ok_or_else(invalid)?; }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Directory(std::path::PathBuf);
    impl Directory {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("screen-fix-image-repair-{}-{nonce}", std::process::id()));
            fs::create_dir(&path).unwrap(); Self(path)
        }
    }
    impl Drop for Directory { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
    fn history(directory: &Path) -> History { history_with_exclusion(directory, true) }
    fn history_with_exclusion(directory: &Path, excluded: bool) -> History {
        use crate::package::{metadata::AttemptClock, revocation::{journal::Owner,
            Observation, ObservationKind, timeline::{Evidence, Scope, Eligibility}}};
        use serde_json::json;
        let context = directory.join("context.jsonl");
        fs::write(&context, json!({"kind":"recorder_control","command":"stop_boundary",
            "admission_epoch":1,"recv_t_us":100000,"cutoff_t_us":100000,"capture_source":"ordinary"}).to_string()+"\n").unwrap();
        let clock: AttemptClock = serde_json::from_value(json!({
            "origin":{"origin_qpc":0,"qpc_frequency":1000000},
            "utc_anchors":[{"admission_epoch":1,"sample":{"qpc":0,"utc_filetime_100ns":1,"qpc_bracket_ticks":0}}],
            "stop":{"epoch":1,"qpc":100000,"time":100000},
            "last_admitted_boundary":{"epoch":1,"qpc":100000,"time":100000}
        })).unwrap();
        let domains = crate::package::revocation::domains::Domains::build(&context, &clock,
            &directory.join("domains"), &|| Ok(())).unwrap();
        let owner = Owner::<Observation>::start(directory.join("evidence.jsonl"), |_| {}).unwrap();
        for (at, allowed) in [(0, true), (10000, !excluded), (20000, true)] {
            let bounds = Bounds::new(SessionTimeUs(at), SessionTimeUs(at)).unwrap();
            assert!(owner.recorder().append(Observation { evidence: Evidence { revision: 0,
                scope: if allowed { Scope::Admission(1) } else { Scope::Attempt }, bounds,
                received: SessionTimeUs(at), eligibility: if allowed { Eligibility::Allowed } else { Eligibility::Unknown }, settled_by: None },
                approval_generation: allowed.then_some(1),
                observation: if allowed { ObservationKind::Snapshot { ordinary_permission: Some(bounds) } } else { ObservationKind::Foreground } }));
        }
        let sources = owner.seal().unwrap().sources(&directory.join("sources")).unwrap();
        History::build(domains, sources, &directory.join("index"), &|| Ok(())).unwrap()
    }
    fn frame(start: i64, end: i64, source: i64) -> Frame {
        serde_json::from_value(serde_json::json!({"seq":1,"monitor":0,"encoded":true,"segment":1,
            "frame_in_segment":0,"pts_100ns":start,"duration_100ns":end-start,"admission_epoch":1,
            "frame_id":{"monitor":0,"epoch":1,"sequence":1},"geometry_version":1,
            "capture_source":"ordinary","approval_generation":1,"source_t_us":source,"capture_recv_t_us":source
        })).unwrap()
    }
    fn segment() -> SegmentSummary {
        serde_json::from_value(serde_json::json!({"monitor":0,"segment":1,"frame_count":1,
            "common_start_us":0,"local_end_100ns":1000000,"geometry":{"display_id":"test",
            "desktop_rect":[0,0,320,240],"source_size":[320,240],"video_size":[320,240]}})).unwrap()
    }
    #[test]
    fn observer_minimum_uses_fixed_stop_and_full_qpc_second() {
        use crate::protocol::{QpcFrequency, QpcTick};
        let frequency = QpcFrequency(std::num::NonZeroU64::new(3_579_545).unwrap());
        let stop = QpcTick(10_000_000);
        assert!(!observer_minimum_elapsed(stop, stop, frequency).unwrap());
        assert!(!observer_minimum_elapsed(stop, QpcTick(13_579_544), frequency).unwrap());
        assert!(observer_minimum_elapsed(stop, QpcTick(13_579_545), frequency).unwrap());
        assert!(observer_minimum_elapsed(stop, QpcTick(99_000_000), frequency).unwrap());
        assert!(observer_minimum_elapsed(stop, QpcTick(9_999_999), frequency).is_err());
        assert!(observer_minimum_elapsed(QpcTick(i64::MIN), QpcTick(i64::MAX), frequency).unwrap());
    }
    #[test]
    fn whole_frame_repair_rejects_uncertainty_and_interior_exclusion() {
        let dir = Directory::new();
        let mut history = history(&dir.0);
        let segment = segment();
        let mut decide = |frame: &Frame, bounds| retained(frame, &segment, bounds, &mut history, &|| Ok(())).unwrap();
        assert_eq!(decide(&frame(50000,80000,6000), (50000,80000)), Some((50000,80000)));
        // Both endpoints are allowed, but a forbidden interval is in between.
        assert_eq!(decide(&frame(50000,250000,6000), (50000,250000)), None);
        assert_eq!(decide(&frame(90000,110000,6000), (90000,110000)), None);
        assert_eq!(decide(&frame(250000,280000,15000), (250000,280000)), None);
        let mut uncertain = frame(250000,280000,21000);
        uncertain.source_uncertainty_us = Some(UncertaintyUs(2000));
        assert_eq!(decide(&uncertain, (250000,280000)), None);
        // A permitted old picture can repeat later, but not across an exclusion.
        assert_eq!(decide(&frame(250000,280000,6000), (250000,280000)), Some((250000,280000)));
        // Same journal row: only the outward rational-container bound makes
        // the guarded envelope cross authorization. Integer rounding hides it.
        assert_eq!(decide(&frame(50000,89999,6000), (50000,89999)), Some((50000,89999)));
        assert_eq!(decide(&frame(50000,89999,6000), (50000,90000)), None);
        assert_eq!(decide(&frame(989000,1000000,99000), (989000,1000000)), None);
        assert!(joins(999999,1000000));
        assert!(!joins(999999,1000001));
        assert!(!joins(1000000,999999));
        assert!(display_span(i64::MAX-1,i64::MAX,REPAIR_GUARD_100NS).is_err());
    }
    #[test]
    fn grouped_frame_is_rechecked_against_changed_final_evidence() {
        let earlier = Directory::new();
        let closed = Directory::new();
        let input = Directory::new();
        let mut earlier_history = history_with_exclusion(&earlier.0, false);
        let mut sealed_history = history(&closed.0);
        fs::create_dir_all(input.0.join("raw")).unwrap();
        fs::create_dir_all(input.0.join("stage/work")).unwrap();
        let original = frame(250000,280000,15000);
        let mut bytes = serde_json::to_vec(&original).unwrap(); bytes.push(b'\n');
        fs::write(path(&input.0,ArtifactKind::Journal(StreamId::Frames)),bytes).unwrap();
        let mut segment = segment();
        segment.encoding = Some(serde_json::from_value(serde_json::json!({
            "admission_epoch":1,"first_frame":{"monitor":0,"epoch":1,"sequence":1},"first_geometry":1,
            "fps":30,"software":true,"configured_peak_bitrate":100000,"configured_mean_bitrate":100000,
            "capacity":{"segment_pictures":1,"staged_slots":2}
        })).unwrap());
        let mut grouped = groups::FrameGroups::build(&input.0,&input.0.join("stage"),"final_global",&|| Ok(())).unwrap();
        let frames = grouped.segment(MonitorId(0),&segment,&|| Ok(())).unwrap();
        let bounds = (250000,280000);
        assert_eq!(retained(&frames[0],&segment,bounds,&mut earlier_history,&|| Ok(())).unwrap(),Some(bounds));
        assert_eq!(retained(&frames[0],&segment,bounds,&mut sealed_history,&|| Ok(())).unwrap(),None);
        assert_eq!(retained(&original,&segment,bounds,&mut sealed_history,&|| Ok(())).unwrap(),None);
        grouped.finish(&|| Ok(())).unwrap();
    }
    #[test]
    fn final_install_preserves_shared_digest_and_removes_revoked_pending_copy() {
        let dir = Directory::new();
        let root = dir.0.join("recording");
        let stage = dir.0.join("stage");
        for path in [&root, &stage] { fs::create_dir_all(path.join("raw/images")).unwrap(); }
        let shared = format!("raw/images/{}.png", "a".repeat(64));
        let revoked = format!("raw/images/{}.png", "b".repeat(64));
        fs::write(root.join(&shared), b"shared").unwrap();
        fs::write(root.join(&revoked), b"revoked").unwrap();
        fs::write(root.join(&revoked).with_extension("png.pending"), b"pending").unwrap();
        let decisions = ImageDecisions::create(&stage.join("decisions")).unwrap();
        decisions.record(&shared, false).unwrap();
        decisions.record(&shared, true).unwrap(); // allowed ordinary or confirmed elevated occurrence
        decisions.record(&shared, false).unwrap(); // later revocation cannot erase that occurrence
        decisions.record(&revoked, false).unwrap();
        assert!(!decisions.revoked(&shared).unwrap());
        assert!(decisions.revoked(&revoked).unwrap());
        assert!(decisions.record("raw/images/../escape.png", true).is_err());
        for stream in [StreamId::Frames, StreamId::Stills] {
            fs::write(path(&root, ArtifactKind::Journal(stream)), b"old\n").unwrap();
            fs::write(path(&stage, ArtifactKind::Journal(stream)), b"new\n").unwrap();
        }
        let staged = Staged { root: stage, video: Vec::new(), streams: Default::default(), images: Vec::new(), image_decisions: decisions };
        assert!(install(&root, &staged, &[], &[], &|| Err(io::Error::other("shutdown"))).is_err());
        assert!(root.join(&revoked).exists(), "cancel before installation preserves original");
        install(&root, &staged, &[], &[], &|| Ok(())).unwrap();
        assert!(root.join(shared).exists());
        assert!(!root.join(&revoked).exists());
        assert!(!root.join(revoked).with_extension("png.pending").exists());
    }
    #[test]
    fn image_inventory_counter_uses_both_reference_columns() {
        let dir = Directory::new();
        fs::create_dir(dir.0.join("raw")).unwrap();
        let images = (0..3).map(|i| crate::package::metadata::ImageFile {
            file: format!("raw/images/{:064x}.png", i), bytes: 1, width: 1, height: 1,
        }).collect::<Vec<_>>();
        fs::write(path(&dir.0, ArtifactKind::Journal(StreamId::Stills)), format!(
            "{}\n", serde_json::json!({"seq":1,"file":&images[0].file[4..],"seen_file":&images[1].file[4..]}))).unwrap();
        assert_eq!(unreferenced_inventory(&dir.0, &dir.0.join("refs"), &images, &|| Ok(())).unwrap(), 1);
    }
}

