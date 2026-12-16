//! Post-capture staging. Originals remain intact until the final accepted
//! revision has been repaired and checked by the package owner.
use crate::package::diagnostics::cause::technical_error;

use std::{borrow::Cow, fs, io, path::Path};
use serde::{Deserialize, Serialize};
use crate::{package::{ArtifactKind, metadata::{MediaFragment, MonitorVideo, SegmentSummary, SelectedSourceKind},
    revocation::{domains::Domain, history::{CaptureRequest, History, PermissionBatch}, journal::{Ordered, SourceOrder}, rows::Rows, timeline::{Bounds, Span}}},
    protocol::{AdmissionEpoch, FrameId, GeometryEpoch, MonitorId, SegmentId, SessionTimeUs, StreamId, UncertaintyUs}};
use crate::package::{journal::StreamSummary, revocation::rows::SummaryTally};
use super::{controller::WorkerSession, repair_video::{self, Piece, Pictures}, mp4};

// Gate 2 bounds both endpoints independently. One extra 100 ns also covers
// joining adjacent samples whose separately rounded duration leaves one tick.
pub(super) const REPAIR_GUARD_100NS: i64 = mp4::TIMING_TOLERANCE_100NS as i64 + 1;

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

/// The caller has already checked the latest capture bound across these rows.
fn frame_display_end(frame: &Frame, segment: &SegmentSummary, bounds: (i64, i64)) -> io::Result<SessionTimeUs> {
    let (start, end) = display(frame, segment)?;
    let base = segment.common_start_us.0.checked_mul(10).ok_or_else(invalid)?;
    Ok(display_span(start.min(base.checked_add(bounds.0).ok_or_else(invalid)?),
        end.max(base.checked_add(bounds.1).ok_or_else(invalid)?), REPAIR_GUARD_100NS)?.end)
}
/// Gate 2 verified the last coded endpoint within the timing tolerance.
pub(super) fn segment_display_bound(segment: &SegmentSummary) -> io::Result<SessionTimeUs> {
    let base = segment.common_start_us.0.checked_mul(10).ok_or_else(invalid)?;
    let end = base.checked_add(segment.local_end_100ns).and_then(|at| at.checked_add(mp4::TIMING_TOLERANCE_100NS as i64)).ok_or_else(invalid)?;
    Ok(display_span(base, end, REPAIR_GUARD_100NS)?.end)
}
/// A live lookup uses exactly the writer-confirmed rows of its current segment.
pub(super) struct CurrentPictures {
    frames: Vec<Frame>,
    container: Vec<(i64, i64)>,
    pub display_through: SessionTimeUs,
}
pub(super) fn segment_input(root: &Path, segment: &SegmentSummary) -> std::path::PathBuf {
    let file = path(root, ArtifactKind::VideoSegment { monitor: segment.monitor, segment: segment.segment });
    if segment.published_bytes.is_none() { file.with_extension("mp4.part") } else { file }
}

pub(super) fn current_pictures(root: &Path, rows: Rows, segment: &SegmentSummary,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<CurrentPictures> {
    let frames = segment_rows(rows, segment, check)?;
    let container = repair_video::container_bounds(&segment_input(root, segment), frames.len(), check)?;
    if frames.len() != container.len() { return Err(invalid()); }
    let mut display_through = SessionTimeUs(0);
    for (frame, bounds) in frames.iter().zip(&container) { display_through = display_through.max(frame_display_end(frame, segment, *bounds)?); }
    Ok(CurrentPictures { frames, container, display_through })
}

struct ClosedMonitor {
    remaining: std::collections::BTreeMap<SegmentId, SegmentSummary>,
    next_id: u32,
    canonical_last: Option<SegmentId>,
    active: Option<ClosedGroup>,
}
struct ClosedGroup {
    segment: SegmentId,
    count: u64,
    consumed: u64,
    mapping: Option<std::vec::IntoIter<(u64, Option<MediaFragment>)>>,
}
impl ClosedGroup {
    fn apply(&mut self, row: &mut serde_json::Value, segment: SegmentId) -> io::Result<bool> {
        if self.segment != segment || row["frame_in_segment"].as_u64() != Some(self.consumed) { return Err(invalid()); }
        if let Some(entries) = &mut self.mapping {
            let (seq, fragment) = entries.next().ok_or_else(invalid)?;
            if row["seq"].as_u64() != Some(seq) { return Err(invalid()); }
            if let Some(part) = fragment { replace_frame_mapping(row, &part)?; }
            else { withdraw_frame(row)?; }
        }
        self.consumed = self.consumed.checked_add(1).ok_or_else(invalid)?;
        Ok(self.consumed == self.count)
    }
}

fn read_segment_frames(first: Frame, mut lookahead: Rows, original: &SegmentSummary,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<Vec<Frame>> {
    let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
    if original.frame_count == 0 || original.frame_count > encoding.capacity.segment_pictures {
        return Err(invalid());
    }
    let mut frames = Vec::new();
    let mut frame = first;
    loop {
        if frame.frame_in_segment != Some(frames.len() as u64) || frame.admission_epoch != encoding.admission_epoch {
            return Err(invalid());
        }
        frames.push(frame);
        if frames.len() as u64 == original.frame_count { break; }
        frame = loop {
            let row = lookahead.next(check)?.ok_or_else(invalid)?;
            if row.get("encoded").is_none() && row["kind"].as_str().is_some() { continue; }
            if !row["encoded"].as_bool().ok_or_else(invalid)? { continue; }
            let candidate: Frame = serde_json::from_value(row).map_err(io::Error::other)?;
            if candidate.monitor != original.monitor { continue; }
            if candidate.segment != Some(original.segment) { return Err(invalid()); }
            break candidate;
        };
    }
    Ok(frames)
}

/// One closed segment and its immutable history decision move to the existing MP4 worker.
pub(super) struct ClosedSegment {
    root: std::path::PathBuf,
    stage: std::path::PathBuf,
    original: SegmentSummary,
    frames: Vec<Frame>,
    container: Vec<(i64, i64)>,
    permissions: Option<PermissionBatch>,
    withdrawn: std::collections::HashSet<FrameId>,
    next_id: u32,
    result: std::sync::mpsc::SyncSender<io::Result<(u32, SegmentRepair)>>,
}

impl ClosedSegment {
    pub(super) fn execute(self, worker: &WorkerSession) {
        let Self { root, stage, original, frames, container, permissions, withdrawn, mut next_id, result } = self;
        let mut mapping = Vec::new();
        let segments = repair_segment(&root, &stage, &original, &frames, container,
            &mut |epoch, source, request| permissions.as_ref().ok_or_else(invalid)?.permits(epoch, source, request),
            worker, &mut next_id, &mut |id| Ok(withdrawn.contains(&id)),
            &mut |seq, fragment| record_mapping(&mut mapping, frames.len(), seq, fragment));
        let _ = result.send(segments.map(|segments| (next_id, SegmentRepair { segments, mapping })));
    }
}

/// Read ahead only through the last picture of this monitor's physical segment.
/// Other monitors may be interleaved. The primary cursor keeps writing in seq order.
fn closed_group(input_media: &Path, stage: &Path, monitor: &mut MonitorVideo, original: SegmentSummary,
    first: Frame, lookahead: Rows, history: &History,
    ordered_batch: &mut impl FnMut(Domain, Vec<Permission>) -> io::Result<PermissionBatch>, worker: &WorkerSession, next_id: &mut u32,
    withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, canonical: bool, codec: &super::live_repair::Owner) -> io::Result<ClosedGroup> {
    let check = || worker.check_media_repair();
    if original.monitor != monitor.monitor { return Err(invalid()); }
    let frames = read_segment_frames(first, lookahead, &original, &check)?;
    let kind = ArtifactKind::VideoSegment { monitor: original.monitor, segment: original.segment };
    let container = repair_video::container_bounds(&segment_input(input_media, &original), frames.len(), &check)?;
    // The closed withdrawal set is immutable for the whole staging pass.
    // Previously withdrawn pictures require no capture or display evidence.
    let mut domain = None;
    let mut excluded = std::collections::HashSet::new();
    let mut requests = Vec::with_capacity(frames.len().saturating_mul(2));
    for (frame, bounds) in frames.iter().zip(&container) {
        check()?;
        let source = frame.capture_source.ok_or_else(invalid)?;
        let id = frame.frame_id.ok_or_else(invalid)?;
        if withdrawn(id)? { excluded.insert(id); continue; }
        let admission = match domain {
            Some(admission) => admission,
            None => history.domain(frame.admission_epoch.0, source)?,
        };
        if source != admission.source { return Err(invalid()); }
        domain = Some(admission);
        requests.push(Permission::Capture(capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?));
        // retained_with validates display timing only after capture survives.
        if let Ok(span) = frame_display_envelope(frame, &original, *bounds) {
            requests.push(Permission::Display(span));
        }
    }
    let permissions = domain.map(|domain| history.permission_batch(domain, requests, &check, |seeds| ordered_batch(domain, seeds))).transpose()?;
    let length = frames.len();
    let (result, completed) = std::sync::mpsc::sync_channel(1);
    codec.closed_segment(ClosedSegment {
        root: input_media.to_owned(), stage: stage.to_owned(), original: original.clone(),
        frames, container, permissions, withdrawn: excluded, next_id: *next_id, result,
    })?;
    let (last_id, SegmentRepair { segments, mapping }) = completed.recv().map_err(|_| invalid())??;
    *next_id = last_id;
    let segment = original.segment;
    let count = original.frame_count;
    let mapping = if let Some(replacements) = segments {
        if mapping.len() != length { return Err(invalid()); }
        monitor.segments.extend(replacements);
        Some(mapping.into_iter())
    } else {
        if original.published_bytes.is_none() { return Err(invalid()); }
        if !canonical { super::move_file(&path(input_media, kind), &path(stage, kind), false)?; }
        monitor.segments.push(original);
        None
    };
    Ok(ClosedGroup { segment, count, consumed: 0, mapping })
}

// Keep at most one journal window and two capture occurrences per row.
fn capture_window<T>(rows: &mut Rows, history: &History,
    ordered_batch: &mut impl FnMut(Domain, Vec<Permission>) -> io::Result<PermissionBatch>,
    check: &dyn Fn() -> io::Result<()>,
    mut prepare: impl FnMut(&serde_json::Value) -> io::Result<(T, [Option<CaptureRequest>; 2])>)
    -> io::Result<Vec<(serde_json::Value, u64, T, [bool; 2])>> {
    let mut window = Vec::new();
    let mut epochs = std::collections::BTreeMap::<u64, Vec<(usize, usize, CaptureRequest)>>::new();
    let mut bytes = 0;
    while window.len() < crate::package::revocation::journal::CHUNK_RECORDS / 2 && bytes < Rows::MAX_LINE_BYTES {
        let Some(row) = rows.next(check)? else { break; };
        let (data, requests) = prepare(&row)?;
        let mut allowed = [false; 2];
        for (half, request) in requests.into_iter().enumerate() {
            if let Some(request) = request {
                let domain = history.domain(request.epoch, request.source)?;
                if let Some(answer) = history.inline_capture(domain, request.bounds)? {
                    allowed[half] = answer;
                    continue;
                }
                epochs.entry(request.epoch).or_default().push((window.len(), half, request));
            }
        }
        let length = rows.last_size();
        window.push((row, length, data, allowed));
        bytes += length;
    }
    for (epoch, uses) in epochs {
        let domain = history.domain(epoch, uses[0].2.source)?;
        let seeds = uses.iter().map(|(_, _, request)| Permission::Capture(request.bounds)).collect();
        let batch = history.permission_batch(domain, seeds, check, |seeds| ordered_batch(domain, seeds))?;
        for (row, half, request) in uses {
            window[row].3[half] = batch.permits(epoch, request.source, Permission::Capture(request.bounds))?;
        }
    }
    Ok(window)
}

fn stage_video(root: &Path, stage: &Path, video: &mut [MonitorVideo], history: &mut History,
    ordered_batch: &mut impl FnMut(Domain, Vec<Permission>) -> io::Result<PermissionBatch>,
    worker: &WorkerSession, reserved: &[MonitorVideo], attempt_root: &Path, withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, original_summary: StreamSummary, codec: &super::live_repair::Owner) -> io::Result<StreamSummary> {
    use crate::package::revocation::rows::Writer;
    let _apartment = super::com_apartment().map_err(|error| io::Error::other(error.to_error(super::FailureComponent::Video)))?;
    let _runtime = super::mf::Runtime::initialize().map_err(|error| io::Error::other(error.to_error(super::FailureComponent::Video)))?;
    let check = || worker.check_media_repair();
    reset_frame_counts(video);
    let mut lanes = std::collections::BTreeMap::new();
    for (index, monitor) in video.iter_mut().enumerate() {
        check()?;
        fs::create_dir_all(stage.join(ArtifactKind::video_dir(monitor.monitor)))?;
        let mut remaining = std::collections::BTreeMap::new();
        let canonical_last = reserved.iter().find(|item| item.monitor == monitor.monitor).and_then(MonitorVideo::last_segment_id);
        let mut next_id = canonical_last.map_or(0, |id| id.0);
        for original in std::mem::take(&mut monitor.segments) {
            next_id = next_id.max(original.segment.0);
            if remaining.insert(original.segment, original).is_some() { return Err(invalid()); }
        }
        if lanes.insert(monitor.monitor, (index, ClosedMonitor { remaining, next_id, canonical_last, active: None })).is_some() { return Err(invalid()); }
    }
    let input = path(root, ArtifactKind::Journal(StreamId::Frames));
    let end = crate::package::journal::ReadablePrefix { rows: original_summary.rows, bytes: fs::metadata(&input)?.len() };
    let mut rows = Rows::prefix(&input, end.rows, end.bytes)?;
    let mut writer = Writer::create(&path(stage, ArtifactKind::Journal(StreamId::Frames)))?;
    let mut tally = SummaryTally::default();
    let mut offset = 0u64;
    loop {
        let window = capture_window(&mut rows, history, ordered_batch, &check, |row| {
            if row.get("encoded").is_none() && row["kind"].as_str().is_some() {
                return Ok((None, [None; 2]));
            }
            let frame = Frame::deserialize(row).map_err(io::Error::other)?;
            let mut request = None;
            if !frame.encoded {
                if let Some(id) = frame.frame_id {
                    let source = frame.capture_source.ok_or_else(invalid)?;
                    let bounds = capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?;
                    if !withdrawn(id)? {
                        request = Some(CaptureRequest { epoch: frame.admission_epoch.0, source, bounds });
                    }
                }
            }
            Ok((Some(frame), [request, None]))
        })?;
        if window.is_empty() { break; }
        for (mut row, length, frame, allowed) in window {
            offset = offset.checked_add(length).ok_or_else(invalid)?;
            let Some(frame) = frame else {
                writer.row(&row)?;
                tally.record(StreamId::Frames, row)?;
                continue;
            };
            if frame.encoded {
                let segment = frame.segment.ok_or_else(invalid)?;
                let (index, lane) = lanes.get_mut(&frame.monitor).ok_or_else(invalid)?;
                if lane.active.is_none() {
                    let original = lane.remaining.remove(&segment).ok_or_else(invalid)?;
                    let lookahead = Rows::resume_prefix(&input, frame.seq, offset, end)?;
                    let canonical = lane.canonical_last.is_some_and(|last| segment <= last);
                    let input_media = if canonical { attempt_root } else { root };
                    lane.active = Some(closed_group(input_media, stage, &mut video[*index], original, frame, lookahead,
                        history, ordered_batch, worker, &mut lane.next_id, withdrawn, canonical, codec)?);
                }
                if lane.active.as_mut().ok_or_else(invalid)?.apply(&mut row, segment)? { lane.active = None; }
            } else if frame.frame_id.is_some() && !allowed[0] {
                withdraw_frame(&mut row)?;
            }
            count_frame(&row, video)?;
            writer.row(&row)?;
            tally.record(StreamId::Frames, row)?;
        }
    }
    for (index, lane) in lanes.into_values() {
        if lane.active.is_some() { return Err(invalid()); }
        let monitor = &mut video[index];
        for (_, original) in lane.remaining {
            if original.frame_count != 0 { return Err(invalid()); }
            let kind = ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: original.segment };
            let canonical = lane.canonical_last.is_some_and(|last| original.segment <= last);
            let input_media = if canonical { attempt_root } else { root };
            let bounds = repair_video::container_bounds(&path(input_media, kind), 0, &check)?;
            if !bounds.is_empty() || original.encoding.is_none() { return Err(invalid()); }
            if !canonical { super::move_file(&path(input_media, kind), &path(stage, kind), false)?; }
            monitor.segments.push(original);
        }
        monitor.close_interval();
        monitor.segments.sort_by_key(|segment| segment.segment);
        monitor.repaired_samples = Some(monitor.segments.iter().try_fold(0_u64, |sum, segment|
            sum.checked_add(segment.frame_count).ok_or_else(invalid))?);
    }
    writer.finish(&check)?;
    tally.finish(original_summary)
}

/// Result of one current segment, bounded by its existing picture capacity.
/// None keeps the original; Some(empty) removes it after the journal update.
pub(super) struct SegmentRepair {
    pub segments: Option<Vec<SegmentSummary>>,
    pub mapping: Vec<(u64, Option<MediaFragment>)>,
}
impl SegmentRepair {
    /// Applies only this job's changed physical rows. The journal writer keeps
    /// sequence/receipt and the current tail through JournalFile::rewrite.
    #[cfg(test)]
    pub(super) fn rewrite_row(&self, row: &mut serde_json::Value) -> io::Result<()> {
        let seq = row["seq"].as_u64().ok_or_else(invalid)?;
        if let Ok(index) = self.mapping.binary_search_by_key(&seq, |entry| entry.0) {
            match &self.mapping[index].1 {
                Some(fragment) => replace_frame_mapping(row, fragment)?,
                None => withdraw_frame(row)?,
            }
        }
        Ok(())
    }
}

/// Frames media rows have no kind; boundary/gap/health rows have a kind.
/// Do not require media fields from service rows or hide malformed pictures.
fn frame_for_segment(row: serde_json::Value, monitor: MonitorId, segment: SegmentId) -> io::Result<Option<Frame>> {
    if row.get("encoded").is_none() && row["kind"].as_str().is_some() { return Ok(None); }
    let encoded = row["encoded"].as_bool().ok_or_else(invalid)?;
    if !encoded { return Ok(None); }
    let row_monitor: MonitorId = serde_json::from_value(row["monitor"].clone()).map_err(io::Error::other)?;
    let row_segment: SegmentId = serde_json::from_value(row["segment"].clone()).map_err(io::Error::other)?;
    if row_monitor != monitor || row_segment != segment { return Ok(None); }
    Ok(Some(serde_json::from_value(row).map_err(io::Error::other)?))
}

/// Stream only the complete visible prefix and retain this segment's pictures.
/// Receipt order is retained; physical picture order must agree with the journal.
#[cfg(test)]
fn segment_frames(root: &Path, prefix: crate::package::journal::ReadablePrefix,
    segment: &SegmentSummary, check: &dyn Fn() -> io::Result<()>) -> io::Result<Vec<Frame>> {
    segment_rows(Rows::prefix(&path(root, ArtifactKind::Journal(StreamId::Frames)), prefix.rows, prefix.bytes)?, segment, check)
}
fn segment_rows(mut rows: Rows, segment: &SegmentSummary, check: &dyn Fn() -> io::Result<()>) -> io::Result<Vec<Frame>> {
    let encoding = segment.encoding.as_ref().ok_or_else(invalid)?;
    if segment.frame_count > encoding.capacity.segment_pictures { return Err(invalid()); }
    let count = usize::try_from(segment.frame_count).map_err(|_| invalid())?;
    let mut frames = Vec::new();
    while let Some(row) = rows.next(check)? {
        let Some(frame) = frame_for_segment(row, segment.monitor, segment.segment)? else { continue; };
        if frames.len() >= count || frame.frame_in_segment != Some(frames.len() as u64)
            || frame.admission_epoch != encoding.admission_epoch { return Err(invalid()); }
        frames.push(frame);
    }
    if frames.len() != count { return Err(invalid()); }
    Ok(frames)
}

pub(super) fn stage_current_segment(root: &Path, stage: &Path,
    pictures: CurrentPictures, original: &SegmentSummary, domain: crate::package::revocation::domains::Domain,
    permissions: impl FnOnce(Vec<Permission>) -> io::Result<crate::package::revocation::history::PermissionBatch>,
    worker: &WorkerSession, mut withdraw_capture: impl FnMut(FrameId, SessionTimeUs) -> io::Result<bool>,
    issued: &mut super::live_repair::Withdrawals) -> io::Result<SegmentRepair> {
    let check = || worker.check_media_repair();
    let CurrentPictures { frames, container, .. } = pictures;
    if domain.epoch != original.encoding.as_ref().ok_or_else(invalid)?.admission_epoch.0 { return Err(invalid()); }
    let mut requests = Vec::with_capacity(frames.len().saturating_mul(2));
    for (frame, bounds) in frames.iter().zip(&container) {
        if frame.admission_epoch.0 != domain.epoch || frame.capture_source != Some(domain.source) { return Err(invalid()); }
        requests.push(Permission::Capture(capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?));
        requests.push(Permission::Display(frame_display_envelope(frame, original, *bounds)?));
    }
    let permissions = permissions(requests)?;
    let mut last_requested = None;
    for frame in &frames {
        check()?;
        let captured = frame.source_t_us.ok_or_else(invalid)?;
        let request = Permission::Capture(capture_bounds(captured, frame.source_uncertainty_us)?);
        if !permissions.permits(domain.epoch, domain.source, request)? {
            let id = frame.frame_id.ok_or_else(invalid)?;
            if last_requested != Some(id) && !issued.contains(id) {
                if withdraw_capture(id, captured)? { issued.insert(id, captured); }
                last_requested = Some(id);
            }
        }
    }
    fs::create_dir_all(stage.join(ArtifactKind::video_dir(original.monitor)))?;
    // This directory belongs to one job. Its file names are local until installation.
    let mut local_id = 0;
    let mut mapping: Vec<(u64, Option<MediaFragment>)> = Vec::new();
    let segments = repair_segment(root, stage, original, &frames, container,
        &mut |epoch, source, request| permissions.permits(epoch, source, request), worker, &mut local_id,
        &mut |id| Ok(issued.contains(id)),
        &mut |seq, fragment| record_mapping(&mut mapping, frames.len(), seq, fragment))?;
    Ok(SegmentRepair { segments, mapping })
}

fn record_mapping(mapping: &mut Vec<(u64, Option<MediaFragment>)>, limit: usize, seq: u64,
    fragment: Option<MediaFragment>) -> io::Result<()> {
    if let Some(fragment) = fragment {
        let index = mapping.binary_search_by_key(&seq, |entry| entry.0).map_err(|_| invalid())?;
        if mapping[index].1.is_some() { return Err(invalid()); }
        mapping[index].1 = Some(fragment);
    } else {
        if seq == 0 || mapping.len() >= limit || mapping.last().is_some_and(|entry| entry.0 >= seq) { return Err(invalid()); }
        mapping.push((seq, None));
    }
    Ok(())
}

/// The old codec/correction algorithm, shared by final staging and one live job.
/// None means unchanged: the current-operation caller keeps the original file.
fn repair_segment(root: &Path, stage: &Path, original: &SegmentSummary, frames: &[Frame], container: Vec<(i64, i64)>,
    permit: &mut impl FnMut(u64, SelectedSourceKind, Permission) -> io::Result<bool>,
    worker: &WorkerSession, next_id: &mut u32,
    withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>,
    mapping: &mut impl FnMut(u64, Option<MediaFragment>) -> io::Result<()>) -> io::Result<Option<Vec<SegmentSummary>>> {
    let check = || worker.check_media_repair();
    let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
    if container.len() != frames.len() { return Err(invalid()); }
    let mut kept = Vec::with_capacity(frames.len());
    // Each physical bound is consumed once. Reuse its slot for decoder timing.
    let mut expected = container;
    for (frame, timing) in frames.iter().zip(&mut expected) {
        let bounds = *timing;
        *timing = (frame.pts_100ns.ok_or_else(invalid)?,
            frame.duration_100ns.filter(|duration| *duration > 0).ok_or_else(invalid)?);
        kept.push(if withdrawn(frame.frame_id.ok_or_else(invalid)?)? {
            None
        } else { retained_with(frame, original, bounds, permit, &check)? });
    }
    if kept.iter().all(Option::is_some) {
        return Ok(None);
    }
    for frame in frames { mapping(frame.seq, None)?; }
    if kept.iter().all(Option::is_none) { return Ok(Some(Vec::new())); }
    let original_path = segment_input(root, original);
    let mut pictures = Pictures::open(&original_path, &expected, original.geometry.video_size).map_err(video_error)?;
    // Every source sample belongs to at most one run. Parts and timing
    // metadata together stay O(N), with N the source segment capacity.
    let mut pending = Vec::new();
    let mut run: Vec<Piece> = Vec::new();
    let mut run_start = 0_i64;
    for (index, kept) in kept.into_iter().enumerate() {
        let Some((start, end)) = kept else { continue; };
        let contiguous = if let Some(last) = run.last() {
            let previous_start = run_start.checked_add(last.pts).ok_or_else(invalid)?;
            let previous_end = previous_start.checked_add(last.duration).ok_or_else(invalid)?;
            last.source_index + 1 == index && joins(previous_end, start)
                && allows_display(&frames[last.source_index], previous_start, start, REPAIR_GUARD_100NS, permit, &check)?
        } else { true };
        if !run.is_empty() && (!contiguous || run.len() as u64 == encoding.capacity.segment_pictures) {
            pending.push(stage_run(&mut pictures, &run, run_start, original, stage, next_id, worker)?);
            run.clear();
        }
        if run.is_empty() {
            run_start = start.div_euclid(10).checked_mul(10).ok_or_else(invalid)?;
        } else if let Some(last) = run.last_mut() {
            // Preserve each original PTS. This only closes a <=100 ns
            // representation gap, and never an excluded source sample.
            let previous_start = run_start.checked_add(last.pts).ok_or_else(invalid)?;
            last.duration = start.checked_sub(previous_start).ok_or_else(invalid)?;
        }
        run.push(Piece { source_index: index, pts: start.checked_sub(run_start).ok_or_else(invalid)?,
            duration: end.checked_sub(start).ok_or_else(invalid)? });
    }
    if !run.is_empty() {
        pending.push(stage_run(&mut pictures, &run, run_start, original, stage, next_id, worker)?);
    }
    drop(run);
    pictures.finish(worker).map_err(video_error)?;
    drop(pictures);
    drop(expected);
    // No source decoder or encoder coexists with gate 2.
    let mut segments = Vec::new();
    for run in pending {
        publish_run(run, frames, original, &mut segments, mapping, permit, worker)?;
    }
    Ok(Some(segments))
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
pub(super) fn display_span(start: i64, end: i64, guard: i64) -> io::Result<Span> {
    if start >= end || guard < 0 { return Err(invalid()); }
    let start = start.checked_sub(guard).ok_or_else(invalid)?.div_euclid(10);
    let end = end.checked_add(guard).and_then(|end| end.checked_add(9)).ok_or_else(invalid)?.div_euclid(10);
    Span::new(SessionTimeUs(start), SessionTimeUs(end)).ok_or_else(invalid)
}
/// Local decision input; no storage backend or additional owner is introduced.
pub(super) use crate::package::revocation::history::Permission;
#[cfg(test)]
fn retained(frame: &Frame, segment: &SegmentSummary, container: (i64, i64), history: &mut History,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<(i64, i64)>> {
    retained_with(frame, segment, container, &mut |epoch, source, request| history.permits(epoch, source, request, check), check)
}
fn allows_display(frame: &Frame, start: i64, end: i64, guard: i64, permit: &mut impl FnMut(u64, SelectedSourceKind, Permission) -> io::Result<bool>,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<bool> {
    let span = display_span(start, end, guard)?;
    check()?;
    permit(frame.admission_epoch.0, frame.capture_source.ok_or_else(invalid)?, Permission::Display(span))
}
fn retained_with(frame: &Frame, segment: &SegmentSummary, container: (i64, i64),
    permit: &mut impl FnMut(u64, SelectedSourceKind, Permission) -> io::Result<bool>,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<(i64, i64)>> {
    check()?;
    let source = frame.capture_source.ok_or_else(invalid)?;
    if frame.approval_generation == Some(0)
        || (source == SelectedSourceKind::Elevated && frame.approval_generation.is_none()) || frame.frame_id.is_none()
        || frame.capture_recv_t_us.is_none() || frame.geometry_version.is_none() { return Err(invalid()); }
    let capture = capture_bounds(frame.source_t_us.ok_or_else(invalid)?, frame.source_uncertainty_us)?;
    if !permit(frame.admission_epoch.0, source, Permission::Capture(capture))? { return Ok(None); }
    let (start, end) = display(frame, segment)?;
    // Whole-frame rejection, including any boundary uncertainty. Never trim
    // or split a doubtful picture into supposedly safe pieces.
    check()?;
    Ok(permit(frame.admission_epoch.0, source,
        Permission::Display(frame_display_envelope(frame, segment, container)?))?.then_some((start, end)))
}
fn frame_display_envelope(frame: &Frame, segment: &SegmentSummary, container: (i64, i64)) -> io::Result<Span> {
    let (start, end) = display(frame, segment)?;
    let origin = segment.common_start_us.0.checked_mul(10).ok_or_else(invalid)?;
    let actual_start = origin.checked_add(container.0).ok_or_else(invalid)?;
    let actual_end = origin.checked_add(container.1).ok_or_else(invalid)?;
    display_span(start.min(actual_start), end.max(actual_end), REPAIR_GUARD_100NS)
}
pub(super) fn capture_bounds(source: SessionTimeUs, uncertainty: Option<UncertaintyUs>) -> io::Result<Bounds> {
    let uncertainty = uncertainty.map_or(0, |value| value.0);
    let uncertainty = i64::try_from(uncertainty).map_err(|_| invalid())?;
    Bounds::new(SessionTimeUs(source.0.checked_sub(uncertainty).ok_or_else(invalid)?),
        SessionTimeUs(source.0.checked_add(uncertainty).ok_or_else(invalid)?)).ok_or_else(invalid)
}
struct PendingRun {
    part: mp4::SegmentToVerify,
    source: std::ops::Range<usize>,
    start: i64,
    output: std::path::PathBuf,
}
fn stage_run(pictures: &mut Pictures<'_>, run: &[Piece], start: i64, original: &SegmentSummary,
    stage: &Path, next_id: &mut u32, worker: &WorkerSession) -> io::Result<PendingRun> {
    worker.check_media_repair()?;
    let encoding = original.encoding.as_ref().ok_or_else(invalid)?;
    *next_id = next_id.checked_add(1).ok_or_else(invalid)?;
    let segment = SegmentId(*next_id);
    // repair_segment starts a new run at every skipped source sample.
    let first = run.first().ok_or_else(invalid)?.source_index;
    let source = first..first.checked_add(run.len()).ok_or_else(invalid)?;
    let output = path(stage, ArtifactKind::VideoSegment { monitor: original.monitor, segment });
    let part = repair_video::encode_run(pictures, run, &output, segment, encoding.fps,
        encoding.capacity.segment_pictures, worker).map_err(video_error)?;
    Ok(PendingRun { part, source, start, output })
}
#[allow(clippy::too_many_arguments)]
fn publish_run(pending: PendingRun, frames: &[Frame], original: &SegmentSummary,
    summaries: &mut Vec<SegmentSummary>, mapping: &mut impl FnMut(u64, Option<MediaFragment>) -> io::Result<()>,
    permit: &mut impl FnMut(u64, SelectedSourceKind, Permission) -> io::Result<bool>, worker: &WorkerSession) -> io::Result<()> {
    let PendingRun { part, source, start, output } = pending;
    let segment = part.segment;
    let run = frames.get(source).ok_or_else(invalid)?;
    let first = run.first().ok_or_else(invalid)?;
    let mut encoding = original.encoding.clone().ok_or_else(invalid)?;
    let published = part.publish(None, &|| worker.media_repair_deadline()).map_err(video_error)?
        .ok_or_else(|| technical_error(io::ErrorKind::Other, "Repair verification was interrupted"))?;
    let check = || worker.check_media_repair();
    let bounds = repair_video::container_bounds(&output, run.len(), &check)?;
    if published.timing.len() != run.len() { return Err(invalid()); }
    for (index, frame) in run.iter().enumerate() {
        let (pts, duration) = published.timing[index];
        let end = pts.checked_add(duration).ok_or_else(invalid)?;
        let from = start.checked_add(pts.min(bounds[index].0)).ok_or_else(invalid)?;
        let through = start.checked_add(end.max(bounds[index].1)).ok_or_else(invalid)?;
        if !allows_display(frame, from, through, 0, permit, &check)? {
            return Err(technical_error(io::ErrorKind::Other, "Repair output escaped its authorized display interval"));
        }
    }
    let format = super::gpu::VideoFormat { source: original.geometry.video_size, content: original.geometry.video_size,
        encoded: original.geometry.video_size, fps: encoding.fps };
    encoding.software = true; encoding.configured_peak_bitrate = format.bitrate(); encoding.configured_mean_bitrate = format.mean_bitrate();
    encoding.first_frame = first.frame_id.ok_or_else(invalid)?; encoding.first_geometry = first.geometry_version.ok_or_else(invalid)?;
    for (index, frame) in run.iter().enumerate() {
        let (pts, duration) = published.timing[index];
        mapping(frame.seq, Some(MediaFragment { segment, frame_in_segment: index as u64,
            pts_100ns: pts, duration_100ns: duration }))?;
    }
    summaries.push(SegmentSummary { monitor: original.monitor, segment, frame_count: run.len() as u64,
        common_start_us: SessionTimeUs(start.div_euclid(10)), local_end_100ns: published.local_end_100ns,
        published_bytes: Some(published.bytes), geometry: original.geometry.clone(), encoding: Some(encoding) });
    Ok(())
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
    if row.get("encoded").is_none() && row["kind"].as_str().is_some() { return Ok(()); }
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
pub(super) fn replace_frame_mapping(row: &mut serde_json::Value, part: &MediaFragment) -> io::Result<()> {
    row["segment"] = serde_json::to_value(part.segment).map_err(io::Error::other)?;
    row["frame_in_segment"] = part.frame_in_segment.into();
    row["pts_100ns"] = part.pts_100ns.into();
    row["duration_100ns"] = part.duration_100ns.into();
    row.as_object_mut().ok_or_else(invalid)?.remove("media_fragments");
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
#[cfg(feature = "dev-log")]
#[derive(Default, Debug, Serialize)]
struct LinkChanges {
    rows: u64,
    changed_rows: u64,
    file_removed: u64,
    seen_removed: u64,
    seen_materialized: u64,
}

#[cfg(feature = "dev-log")]
impl LinkChanges {
    fn presence(row: &serde_json::Value) -> [bool; 3] {
        [still_file(row, false).is_some(), still_file(row, true).is_some(), row["seen_file"].is_string()]
    }
    fn observe(&mut self, before: [bool; 3], row: &serde_json::Value) {
        let after = Self::presence(row);
        self.rows += 1;
        self.changed_rows += u64::from(before != after);
        self.file_removed += u64::from(before[0] && !after[0]);
        self.seen_removed += u64::from(before[1] && !after[1]);
        self.seen_materialized += u64::from(!before[2] && after[2]);
    }
}

// Stability belongs to an occurrence, not to the underlying PNG or FrameId.
// The inclusive Bounds API represents [source, source + 500 ms) exactly.
fn quiet_bounds(row: &serde_json::Value) -> io::Result<Option<Bounds>> {
    if row["kind"] != "still" || !row["file"].is_string()
        || !(row["trigger"] == "settled" || (row["trigger"] == "final" && row["role"] == "final_save_settled"))
    { return Ok(None); }
    let start = row["frame"]["source_t_us"].as_i64().ok_or_else(invalid)?;
    let end = start.checked_add(super::stills::SETTLED_QUIET_US).ok_or_else(invalid)?;
    if row["settled_confirmed_t_us"].as_i64().is_none_or(|t| t < end)
        || still_file(row, true).is_some() { return Err(invalid()); }
    Ok(Some(Bounds { earliest: SessionTimeUs(start), latest: SessionTimeUs(end - 1) }))
}

fn drop_interrupted(row: &mut serde_json::Value) {
    drop_before(row, "capture_interval_changed");
}

fn drop_before(row: &mut serde_json::Value, reason: &str) {
    use serde_json::json;
    row["kind"] = json!("still_dropped");
    row["reason"] = json!(reason);
    row["outcome"] = json!({"kind":"dropped","reason":reason});
    for field in ["file", "frame", "frame_obs_id", "source_t_us", "width", "height", "settled_confirmed_t_us"] {
        row[field] = serde_json::Value::Null;
    }
}

fn tail_requests(row: &serde_json::Value, uses: &StillUses, through: u64)
    -> io::Result<[Option<CaptureRequest>; 2]> {
    let mut second = uses.seen;
    if row["seq"].as_u64().ok_or_else(invalid)? > through
        && let Some(request) = uses.before && let Some(bounds) = quiet_bounds(row)?
    {
        second = Some(CaptureRequest { bounds, ..request });
    }
    Ok([uses.before, second])
}

fn apply_tail(row: &mut serde_json::Value, uses: StillUses, allowed: [bool; 2], quiet: bool,
    record: &mut impl FnMut(&str, bool) -> io::Result<()>) -> io::Result<()> {
    if quiet && allowed[0] && !allowed[1] {
        // The capture itself remains authorized for other uses.
        drop_interrupted(row);
        return Ok(());
    }
    apply_still_permissions(row, uses, allowed[0], !quiet && allowed[1], record)
}

#[derive(Default)]
pub(super) struct SweepStats { read: u64, checked: u64, dropped: u64, relocated: bool }

/// Run on the Stills writer. Commit only the contiguous mature prefix.
/// Later appends can refer to an older frame, so never use elapsed time as a cursor.
pub(super) fn sweep_settled(mut writer: crate::package::journal::JournalFile,
    now: SessionTimeUs, bans: &super::context::BanSnapshot, check: &dyn Fn() -> io::Result<()>,
    stats: &mut SweepStats,
) -> Result<crate::package::journal::JournalFile, crate::package::journal::JournalError> {
    use crate::package::journal::{JournalError, JournalStep, ReadablePrefix};
    #[cfg(feature = "dev-log")]
    let started = std::time::Instant::now();
    let version = writer.rewrite_version();
    let (previous, mut cursor) = writer.settled_cursor().unwrap_or((version, ReadablePrefix { rows: 0, bytes: 0 }));
    let from = cursor.rows;
    if from == writer.written_rows() { return Ok(writer); }
    let end = match writer.readable_prefix() {
        Ok(end) => end,
        Err(e) => { writer.abandon_buffer(); return Err(e); }
    };
    let path = writer.stills_path().to_owned();
    let cutoff = now.0.saturating_sub(super::live_repair::CLEANUP_PERIOD.as_micros() as i64);
    let mut changes = Vec::new();
    let scan = (|| -> io::Result<()> {
        if previous != version {
            cursor.bytes = Rows::after_sequence(&path, from, end, check)?;
            stats.relocated = true;
        }
        let mut rows = Rows::resume_prefix(&path, from, cursor.bytes, end)?;
        while let Some(row) = rows.next(check)? {
            stats.read += 1;
            if let Some(bounds) = quiet_bounds(&row)? {
                // Equality is still eligible for a withdrawal. A delayed sweep
                // with incomplete history hands the remaining suffix to Stop.
                if bounds.latest.0 + 1 >= cutoff || bans.settled_trimmed.is_some_and(|t| t > bounds.earliest) {
                    break;
                }
                stats.checked += 1;
                let epoch = AdmissionEpoch(row["admission_epoch"].as_u64().ok_or_else(invalid)?);
                if bans.prohibited(epoch, bounds) { changes.push(cursor.rows + 1); }
            }
            cursor.rows += 1;
            cursor.bytes += rows.last_size();
        }
        Ok(())
    })();
    if let Err(source) = scan {
        writer.abandon_buffer();
        return Err(JournalError { stream: StreamId::Stills, step: JournalStep::Read, source: Some(source) });
    }
    if !changes.is_empty() {
        stats.dropped = changes.len() as u64;
        let mut changes = changes.into_iter().peekable();
        writer = writer.rewrite(&path.with_extension("live.pending"), |row| {
            let seq = row["seq"].as_u64().ok_or_else(invalid)?;
            if changes.next_if_eq(&seq).is_some() { drop_interrupted(row); }
            Ok(())
        }, check)?;
    }
    // A rewrite invalidates the byte offset, never the committed sequence.
    writer.commit_settled(version, cursor);
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("approval_repair", "action=settled_sweep from={} through={} read={} checked={} dropped={} relocated={} elapsed_us={}",
        from, cursor.rows, stats.read, stats.checked, stats.dropped, stats.relocated, started.elapsed().as_micros());
    Ok(writer)
}

fn stage_stills(root: &Path, stage: &Path, withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, history: &History,
    ordered_batch: &mut impl FnMut(Domain, Vec<Permission>) -> io::Result<PermissionBatch>, worker: &WorkerSession, decisions: &mut ImageDecisions<'_>, original_summary: StreamSummary)
    -> io::Result<StreamSummary> {
    use crate::package::revocation::rows::Writer;
    let check = || worker.check_media_repair();
    let mut rows = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Stills)))?;
    let mut writer = Writer::create(&path(stage, ArtifactKind::Journal(StreamId::Stills)))?;
    #[cfg(feature = "dev-log")]
    let (mut links, began) = (LinkChanges::default(), std::time::Instant::now());
    let mut tally = SummaryTally::default();
    #[cfg(feature = "dev-log")]
    let mut permission = std::time::Duration::ZERO;
    loop {
        #[cfg(feature = "dev-log")]
        let check_begin = std::time::Instant::now();
        let window = capture_window(&mut rows, history, ordered_batch, &check, |row| {
            let uses = still_uses(row, &|_| true, &mut |id| withdrawn(id))?;
            let through = original_summary.settled_cursor.map_or(0, |(_, prefix)| prefix.rows);
            let requests = match &uses {
                Some(u) => tail_requests(row, u, through)?,
                None => [None; 2],
            };
            let quiet = requests[1].is_some() && uses.as_ref().is_some_and(|u| u.seen.is_none());
            Ok(((uses, quiet), requests))
        })?;
        #[cfg(feature = "dev-log")]
        { permission += check_begin.elapsed(); }
        if window.is_empty() { break; }
        for (mut row, _, (uses, quiet), allowed) in window {
            #[cfg(feature = "dev-log")]
            let before_links = LinkChanges::presence(&row);
            let mut flags = std::collections::BTreeMap::new();
            if let Some(uses) = uses {
                apply_tail(&mut row, uses, allowed, quiet, &mut |file, allowed| {
                    *flags.entry(file.to_owned()).or_default() |= image_flag(allowed);
                    Ok(())
                })?;
            }
            writer.row(&row)?;
            #[cfg(feature = "dev-log")]
            links.observe(before_links, &row);
            decisions.record_row(&row, flags)?;
            tally.record(StreamId::Stills, row)?;
        }
    }
    writer.finish(&check)?;
    #[cfg(feature = "dev-log")]
    {
        let elapsed = began.elapsed();
        crate::devlog::devlog!("approval_repair", "action=stage_stills elapsed_us={} temporary_files=1 bytes={:?} links={links:?} read_permission_us={} write_links_us={} input_bytes={:?}",
            elapsed.as_micros(), fs::metadata(path(stage, ArtifactKind::Journal(StreamId::Stills))).ok().map(|m| m.len()),
            permission.as_micros(), elapsed.saturating_sub(permission).as_micros(),
            fs::metadata(path(root, ArtifactKind::Journal(StreamId::Stills))).ok().map(|m| m.len()));
    }
    tally.finish(original_summary)
}
struct StillUses {
    before_file: Option<String>, seen_file: Option<String>,
    before: Option<CaptureRequest>, seen: Option<CaptureRequest>,
}
/// Share the old validation/withdrawal ordering between row transformation and
/// digest lookup. No pixels or attempt-wide occurrence list is retained.
fn still_uses(row: &serde_json::Value, selected: &impl Fn(&str) -> bool, withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>) -> io::Result<Option<StillUses>> {
    let kind = row["kind"].as_str().unwrap_or("");
    if kind != "still" && kind != "still_dropped" { return Ok(None); }
    let epoch = row["admission_epoch"].as_u64().ok_or_else(invalid)?;
    let before_file = still_file(row, false).map(str::to_owned);
    let seen_file = still_file(row, true).map(str::to_owned);
    let mut request = |field: &str, file: &Option<String>| -> io::Result<Option<CaptureRequest>> {
        if !file.as_deref().is_some_and(selected) { return Ok(None); }
        let frame = &row[field];
        let source: SelectedSourceKind = serde_json::from_value(frame["capture_source"].clone()).map_err(io::Error::other)?;
        if (source == SelectedSourceKind::Elevated || !frame["approval_generation"].is_null())
            && frame["approval_generation"].as_u64().is_none_or(|generation| generation == 0)
            || frame["id"].is_null() || frame["recv_t_us"].as_i64().is_none() { return Err(invalid()); }
        if withdrawn(serde_json::from_value(frame["id"].clone()).map_err(io::Error::other)?)? { return Ok(None); }
        let uncertainty = serde_json::from_value(frame["source_uncertainty_us"].clone()).map_err(io::Error::other)?;
        Ok(Some(CaptureRequest { epoch, source, bounds:
            capture_bounds(SessionTimeUs(frame["source_t_us"].as_i64().ok_or_else(invalid)?), uncertainty)? }))
    };
    let before = request("frame", &before_file)?;
    let seen = request("seen_frame", &seen_file)?;
    Ok(Some(StillUses { before_file, seen_file, before, seen }))
}
/// Exercise the production transformation with every file selected.
#[cfg(test)]
pub(super) fn correct_still_row(row: &mut serde_json::Value,
    permit: &mut impl FnMut(u64, SelectedSourceKind, Bounds) -> io::Result<bool>,
    withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>,
    record: &mut impl FnMut(&str, bool) -> io::Result<()>) -> io::Result<()> {
    correct_selected_still_row(row, |_| true, permit, withdrawn, record)
}
fn correct_selected_still_row(row: &mut serde_json::Value, selected: impl Fn(&str) -> bool,
    permit: &mut impl FnMut(u64, SelectedSourceKind, Bounds) -> io::Result<bool>,
    withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>,
    record: &mut impl FnMut(&str, bool) -> io::Result<()>) -> io::Result<()> {
    if let Some(uses) = still_uses(row, &selected, withdrawn)? {
        let StillUses { ref before_file, ref seen_file, before, seen } = uses;
        let mut allowed = |request: Option<CaptureRequest>| request.map_or(Ok(false), |request|
            permit(request.epoch, request.source, request.bounds));
        let before_allowed = before_file.as_deref().is_some_and(|file| !selected(file)) || allowed(before)?;
        let seen_allowed = if seen.is_some() && seen == before {
            before_allowed
        } else {
            seen_file.as_deref().is_some_and(|file| !selected(file)) || allowed(seen)?
        };
        apply_still_permissions(row, uses, before_allowed, seen_allowed, record)?;
    }
    Ok(())
}
fn apply_still_permissions(row: &mut serde_json::Value, uses: StillUses, before_allowed: bool, seen_allowed: bool,
    record: &mut impl FnMut(&str, bool) -> io::Result<()>) -> io::Result<()> {
    use serde_json::json;
    let StillUses { before_file, seen_file, .. } = uses;
    if before_file.is_some() && !before_allowed {
        record(&format!("raw/{}", before_file.as_deref().ok_or_else(invalid)?), false)?;
        drop_before(row, "approval_revoked");
    }
    if seen_file.is_some() && !seen_allowed {
        record(&format!("raw/{}", seen_file.as_deref().ok_or_else(invalid)?), false)?;
        row.as_object_mut().ok_or_else(invalid)?.remove("seen_file");
        row["seen_frame"] = serde_json::Value::Null; row["seen_obs_id"] = serde_json::Value::Null;
        row["seen_outcome"] = json!({"kind":"dropped", "reason":"approval_revoked"});
    } else if seen_allowed && !before_allowed {
        row["seen_file"] = json!(seen_file);
    }
    if before_allowed { record(&format!("raw/{}", before_file.ok_or_else(invalid)?), true)?; }
    if seen_allowed { record(&format!("raw/{}", seen_file.ok_or_else(invalid)?), true)?; }
    Ok(())
}

/// A confirmed withdrawal changes just its half, including the implicit
/// same-file seen half. Other published/pending uses retain the existing file.
fn withdraw_still_images(row: &mut serde_json::Value, targets: &std::collections::BTreeSet<String>,
    withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>) -> io::Result<bool> {
    if !["file", "seen_file"].iter().filter_map(|field| row[*field].as_str())
        .any(|file| targets.contains(&format!("raw/{file}"))) { return Ok(false); }
    let mut changed = false;
    correct_selected_still_row(row, |file| targets.contains(&format!("raw/{file}")),
        &mut |_, _, _| Ok(true), withdrawn, &mut |_, allowed| { changed |= !allowed; Ok(()) })?;
    Ok(changed)
}

/// Run on the Stills journal thread, in order with its existing appends.
pub(super) fn correct_current_stills(mut writer: crate::package::journal::JournalFile, root: &Path,
    targets: &std::collections::BTreeSet<String>,
    withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>, check: &dyn Fn() -> io::Result<()>)
    -> Result<crate::package::journal::JournalFile, crate::package::journal::JournalError> {
    use crate::package::journal::{JournalError, JournalStep};
    let prefix = match writer.readable_prefix() {
        Ok(prefix) => prefix,
        Err(error) => { writer.abandon_buffer(); return Err(error); }
    };
    let journal = path(root, ArtifactKind::Journal(StreamId::Stills));
    #[cfg(feature = "dev-log")]
    let (start, mut scanned, mut links) = (std::time::Instant::now(), 0_u64, LinkChanges::default());
    let scan = (|| -> io::Result<bool> {
        let mut rows = Rows::prefix(&journal, prefix.rows, prefix.bytes)?;
        while let Some(mut row) = rows.next(check)? {
            #[cfg(feature = "dev-log")]
            { scanned += 1; }
            if withdraw_still_images(&mut row, targets, withdrawn)? { return Ok(true); }
        }
        Ok(false)
    })();
    #[cfg(feature = "dev-log")]
    let scan_us = start.elapsed().as_micros();
    #[cfg(feature = "dev-log")]
    let mut rewrite_us = None;
    match scan {
        Ok(true) => {
            #[cfg(feature = "dev-log")]
            let began = std::time::Instant::now();
            writer = writer.rewrite(&journal.with_extension("live.pending"), |row| {
                #[cfg(feature = "dev-log")]
                let before = LinkChanges::presence(row);
                withdraw_still_images(row, targets, withdrawn)?;
                #[cfg(feature = "dev-log")]
                links.observe(before, row);
                Ok(())
            }, check)?;
            #[cfg(feature = "dev-log")]
            { rewrite_us = Some(began.elapsed().as_micros()); }
        }
        Ok(false) => {},
        Err(source) => {
            writer.abandon_buffer();
            return Err(JournalError { stream: StreamId::Stills, step: JournalStep::Read, source: Some(source) });
        }
    }
    #[cfg(feature = "dev-log")]
    {
        let temporary_bytes = rewrite_us.and_then(|_| fs::metadata(&journal).ok().map(|m| m.len()));
        crate::devlog::devlog!("approval_repair", "action=live_stills targets={} scan_rows={scanned} scan_us={scan_us} input_rows={} input_bytes={} rewrite_us={rewrite_us:?} temporary_files={} temporary_bytes={temporary_bytes:?} links={links:?}",
            targets.len(), prefix.rows, prefix.bytes, u8::from(rewrite_us.is_some()));
        #[cfg(test)]
        eprintln!("PERF_REFERENCES {}", serde_json::json!({"targets":targets.len(),"scan_rows":scanned,
            "scan_us":scan_us,"input_rows":prefix.rows,"input_bytes":prefix.bytes,"rewrite_us":rewrite_us,
            "temporary_files":u8::from(rewrite_us.is_some()),"temporary_bytes":temporary_bytes,"links":links}));
    }
    Ok(writer)
}

struct Staged<'a> {
    root: std::path::PathBuf,
    video: Vec<MonitorVideo>,
    streams: std::collections::BTreeMap<StreamId, crate::package::journal::StreamSummary>,
    images: Vec<crate::package::metadata::ImageFile>,
    image_decisions: ImageDecisions<'a>,
}
fn stage_revision<'a, 'image>(root: &Path, directory: &Path, mut staged_video: Vec<MonitorVideo>,
    mut staged_streams: std::collections::BTreeMap<StreamId, crate::package::journal::StreamSummary>,
    metadata: &crate::package::metadata::MetadataOwner, history: &mut History, source_order: &SourceOrder, worker: &WorkerSession,
    source_images: impl Iterator<Item = Cow<'image, crate::package::metadata::ImageFile>>, reserved: &[MonitorVideo], mut image_decisions: ImageDecisions<'a>,
    withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, codec: &super::live_repair::Owner) -> io::Result<Staged<'a>> {
    let check = || worker.check_media_repair();
    check()?;
    for child in ["raw/video", "work"] { fs::create_dir_all(directory.join(child))?; }
    // The PNG and live-repair owners are closed. Native image provenance and
    // withdrawal evidence stay in the attempt; corrected media/rows come from
    // the current stage, including on a second pass after the accepted tail.
    let evidence_root = metadata.layout().root();
    let work = directory.join("work");
    let journals = (|| -> io::Result<_> {
        let mut current: Option<(u64, Ordered)> = None;
        let mut ordered_batch = |domain: Domain, requests| {
            if current.as_ref().is_none_or(|(epoch, _)| *epoch != domain.epoch) {
                if current.take().is_some() && source_order.revision() != 0 {
                    fs::remove_dir_all(&work)?;
                }
                current = Some((domain.epoch, source_order.resolve_for_operation(domain.epoch, &work, &check)?));
            }
            let (_, ordered) = current.as_ref().ok_or_else(invalid)?;
            PermissionBatch::build(domain, Some(ordered), requests, &check)
        };
        let frames = stage_video(root, directory, &mut staged_video, history, &mut ordered_batch, worker, reserved, evidence_root, withdrawn,
            staged_streams.get(&StreamId::Frames).ok_or_else(invalid)?.clone(), codec)?;
        let stills = stage_stills(root, directory, withdrawn, history, &mut ordered_batch, worker, &mut image_decisions,
            staged_streams.get(&StreamId::Stills).ok_or_else(invalid)?.clone())?;
        Ok((frames, stills))
    })();
    let cleanup = fs::remove_dir_all(&work);
    let (frames, stills) = journals?;
    cleanup?;
    let images = image_decisions.inventory(source_images, &check)?;
    // Validation reads immutable Input, Context and PNG assets directly from
    // the closed attempt. Only the corrected journals and video use this stage.
    staged_streams.insert(StreamId::Frames, frames);
    staged_streams.insert(StreamId::Stills, stills);
    metadata.validate_repair(directory, &staged_streams, &staged_video, &images, reserved, &check)?;
    check()?;
    Ok(Staged { root: directory.to_owned(), video: staged_video, streams: staged_streams, images, image_decisions })
}

/// One worker owns staging, accepted-tail reconciliation and final installation. The public
/// manifest remains Incomplete throughout every rename and cleanup operation.
pub(super) fn finish_recording(worker: &WorkerSession, start: io::Result<super::controller::RepairStart>,
    limits: &mut super::controller::PackageLimits, metadata: &mut crate::package::metadata::MetadataOwner,
    video: &mut Vec<MonitorVideo>, streams: &mut std::collections::BTreeMap<StreamId, crate::package::journal::StreamSummary>,
    png: &mut Option<crate::package::metadata::PngCounters>, png_withdrawals: super::live_repair::Withdrawals,
    foreground: &mut Option<super::context::Foreground>,
    evidence: &mut Option<crate::package::revocation::journal::Owner<crate::package::revocation::raw::Raw>>,
    live: &mut Option<super::live_repair::Owner>) -> io::Result<()> {
    #[cfg(feature = "dev-log")]
    let _diagnostics = super::video_diagnostics::OwnerSession::start();
    use crate::package::revocation::domains::Domains;
    let png = png.as_mut().ok_or_else(|| technical_error(io::ErrorKind::Other, "Missing closed PNG owner counters"))?;
    let start = start?;
    *limits = start.limits;
    let clock = start.clock;
    if !streams.contains_key(&StreamId::Frames) { return Err(invalid()); }
    let mut codec = live.take().ok_or_else(invalid)?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=live_finish_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
    let mut withdrawals = codec.finish_live(video)?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=live_finish_end qpc={:?}", crate::platform::windows::clock::qpc().ok());
    withdrawals.include(png_withdrawals);
    let check = || worker.check_repair();
    let root = metadata.layout().root().to_owned();
    let withdrawn = |id| Ok(withdrawals.contains(id));
    let work = root.join("repair");
    fs::create_dir(&work)?;
    metadata.set_clock(clock);
    let clock = metadata.clock().ok_or_else(invalid)?;
    metadata.reconcile_closed_media(video, &check)?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=preliminary_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
    #[cfg(feature = "dev-log")]
    let first_start = std::time::Instant::now();
    let prefix = evidence.as_ref().ok_or_else(invalid)?.snapshot(crate::package::journal::Flush::Buffered, &check)?;
    let context = path(&root, ArtifactKind::Journal(StreamId::Context));
    let domains = Domains::build(&context, clock, &check)?;
    let source_images = metadata.repair_images()?;
    let (final_stage, overflow, seal) = prefix.with_source(clock.origin, &work.join("provisional-source"), &check, |original| {
        let (mut provisional_history, images) = closed_image_history(&root, domains, &original,
            &work.join("provisional-index"), source_images, &withdrawn, &check)?;
        #[cfg(feature = "dev-log")]
        let first_prepare = first_start.elapsed();
        let provisional = stage_revision(&root, &work.join("provisional"), video.clone(), streams.clone(), metadata,
            &mut provisional_history, &original, worker, source_images.iter().map(Cow::Borrowed), video, images, &withdrawn, &codec)?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=preliminary_end qpc={:?} revision={} source_bytes={} prepare_us={} stage_us={} images_in={} images_out={}",
            crate::platform::windows::clock::qpc().ok(), prefix.revision(), prefix.readable_prefix().bytes, first_prepare.as_micros(),
            first_start.elapsed().saturating_sub(first_prepare).as_micros(), source_images.len(), provisional.images.len());
        wait_observer_minimum(worker, clock)?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=foreground_finish_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
        // Every accepted event during preliminary repair still belongs to the
        // final history. Unhook, finish callback delivery, drain, then seal.
        foreground.as_mut().ok_or_else(invalid)?.finish()
            .map_err(|error| io::Error::other(error.to_error(super::FailureComponent::Context)))?;
        foreground.take();
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=foreground_released qpc={:?}", crate::platform::windows::clock::qpc().ok());
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=seal_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
        let seal = evidence.take().ok_or_else(invalid)?.seal()?;
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=seal_end qpc={:?} revision={} source_bytes={:?}", crate::platform::windows::clock::qpc().ok(), seal.revision(), seal.source_bytes());
        let revision = seal.revision();
        check()?;
        // Both passes use the same closed context journal and Stop clock. Only
        // foreground evidence could change while preliminary repair ran.
        let (final_stage, before) = seal.with_source(clock.origin, &work.join("final-source"), &check, |source| {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("stop", "phase=compare_begin qpc={:?} provisional={} sealed={revision}", crate::platform::windows::clock::qpc().ok(), prefix.revision());
            #[cfg(feature = "dev-log")]
            let compare_start = std::time::Instant::now();
            let changed = provisional_history.apply_sealed(&original, &source, &work.join("verify-epoch"), &context, clock, &check)?;
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("stop", "phase=compare_end qpc={:?} provisional={} sealed={revision} second_pass={changed} compare_us={}", crate::platform::windows::clock::qpc().ok(), prefix.revision(), compare_start.elapsed().as_micros());
            metadata.reconcile_closed_media(video, &check)?;
            let (stage, stills_root) = if changed {
                #[cfg(feature = "dev-log")]
                crate::devlog::devlog!("stop", "phase=second_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
                #[cfg(feature = "dev-log")]
                let (second_start, images_in) = (std::time::Instant::now(), provisional.images.len());
                drop(provisional.image_decisions);
                let images = closed_png_decisions(&root, &work, &provisional_history, &source, source_images, &withdrawn, &check)?;
                #[cfg(feature = "dev-log")]
                let second_prepare = second_start.elapsed();
                let stage = stage_revision(&provisional.root, &work.join("final"), provisional.video,
                    provisional.streams, metadata, &mut provisional_history, &source, worker,
                    provisional.images.into_iter().map(Cow::Owned), video, images, &withdrawn, &codec)?;
                #[cfg(feature = "dev-log")]
                crate::devlog::devlog!("stop", "phase=second_end qpc={:?} revision={revision} prepare_us={} stage_us={} images_in={images_in} images_out={}",
                    crate::platform::windows::clock::qpc().ok(), second_prepare.as_micros(),
                    second_start.elapsed().saturating_sub(second_prepare).as_micros(), stage.images.len());
                (stage, provisional.root)
            } else {
                crate::devlog::devlog!("approval_repair", "action=reuse_staged revision={revision}");
                (provisional, root.clone())
            };
            // Keep the actual input journal open across replacement, only on overflow.
            let before = stage.image_decisions.overflow.then(|| Rows::open(&path(&stills_root,
                ArtifactKind::Journal(StreamId::Stills)))).transpose()?;
            Ok((stage, before))
        })?;
        Ok((final_stage, before.map(|rows| (rows, provisional_history)), seal))
    })?;
    codec.close_jobs();
    let revision = seal.revision();
    seal.check()?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=install_begin qpc={:?} overflow_cleanup={}", crate::platform::windows::clock::qpc().ok(), overflow.is_some());
    if let Some((mut before, history)) = overflow {
        // Both staging passes and their cleanup succeeded before installation.
        seal.with_source(clock.origin, &work.join("cleanup-source"), &check, |source| {
            seal.check()?;
            install(&root, &final_stage, video, &check)?;
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("stop", "phase=overflow_cleanup_begin qpc={:?}", super::clock::qpc().ok());
            let result = cleanup_remaining_png(&root, &work, &final_stage.image_decisions, &mut before,
                &history, &source, &withdrawn, &check);
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("stop", "phase=overflow_cleanup_end qpc={:?} ok={}", super::clock::qpc().ok(), result.is_ok());
            result
        })?;
    } else {
        install(&root, &final_stage, video, &check)?;
    }
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=install_end qpc={:?}", crate::platform::windows::clock::qpc().ok());
    drop(withdrawals);
    seal.check()?;
    let Staged { images, video: repaired_video, streams: repaired_streams, image_decisions, .. } = final_stage;
    drop(image_decisions);
    fs::remove_dir_all(&work)?;
    metadata.install_repaired_images(images);
    *video = repaired_video;
    *streams = repaired_streams;
    metadata.reconcile_closed_media(video, &check)?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=validate_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
    metadata.validate_repair(&root, streams, video, metadata.repair_images()?, video, &check)?;
    check()?;
    seal.check()?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=validate_end qpc={:?} revision={revision}", crate::platform::windows::clock::qpc().ok());
    worker.repaired(revision)?;
    metadata.set_approval_revision(revision);
    png.unreferenced_images = 0;
    crate::devlog::devlog!("approval_repair", "action=committed revision={revision}");
    Ok(())
}
/// Called after normal postprocessing/staging. The fixed Stop boundary is
/// never reset by an event; shutdown/suspend checks override the minimum wait.
fn wait_observer_minimum(worker: &WorkerSession, clock: &crate::package::metadata::AttemptClock) -> io::Result<()> {
    let stop = clock.stop.ok_or_else(invalid)?;
    #[cfg(feature = "dev-log")]
    let mut first_sample = true;
    loop {
        worker.check_repair()?;
        let now = super::clock::qpc().map_err(video_error)?;
        #[cfg(feature = "dev-log")]
        if first_sample {
            first_sample = false;
            let frequency = clock.origin.qpc_frequency.0.get();
            let remaining = (i128::from(stop.qpc.0) + i128::from(frequency) - i128::from(now.0)).max(0);
            crate::devlog::devlog!("stop", "phase=observer_begin stop={:?} qpc={now:?} frequency={frequency} remaining_ticks={remaining}", stop.qpc);
        }
        if observer_minimum_elapsed(stop.qpc, now, clock.origin.qpc_frequency)? {
            #[cfg(feature = "dev-log")]
            crate::devlog::devlog!("stop", "phase=observer_end qpc={now:?}");
            return worker.check_repair();
        }
        let frequency = i128::from(clock.origin.qpc_frequency.0.get());
        let remaining = frequency - (i128::from(now.0) - i128::from(stop.qpc.0));
        let nanos = (remaining * 1_000_000_000 + frequency - 1) / frequency;
        let interval = std::time::Duration::from_nanos(nanos as u64);
        let wait = worker.media_repair_wait_deadline().map_or(interval, |deadline|
            interval.min(deadline.saturating_duration_since(std::time::Instant::now())));
        std::thread::park_timeout(wait);
    }
}
fn observer_minimum_elapsed(stop: crate::protocol::QpcTick, now: crate::protocol::QpcTick,
    frequency: crate::protocol::QpcFrequency) -> io::Result<bool> {
    let elapsed = i128::from(now.0) - i128::from(stop.0);
    if elapsed < 0 { return Err(technical_error(io::ErrorKind::Other, "Observer clock precedes Stop")); }
    Ok(elapsed >= i128::from(frequency.0.get()))
}
fn install(root: &Path, staged: &Staged<'_>, originals: &[MonitorVideo],
    check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    check()?;
    for monitor in &staged.video {
        let canonical_last = originals.iter().find(|item| item.monitor == monitor.monitor).and_then(MonitorVideo::last_segment_id);
        for segment in &monitor.segments {
            check()?;
            if canonical_last.is_some_and(|last| segment.segment <= last) { continue; }
            let kind = ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: segment.segment };
            super::move_file(&path(&staged.root, kind), &path(root, kind), false)?;
        }
    }
    for stream in [StreamId::Frames, StreamId::Stills] {
        super::replace_manifest(&path(&staged.root, ArtifactKind::Journal(stream)), &path(root, ArtifactKind::Journal(stream)), check)?;
    }
    // Required cleanup precedes publication; failures cannot be reclassified
    // as success. Auxiliary remnants outside the frozen inventories keep their
    // prior policy and are not guessed to be ordinary revoked files.
    for monitor in originals {
        // stage_video sorts each monitor's retained and replacement segments by ID.
        let installed = staged.video.iter().find(|next| next.monitor == monitor.monitor);
        for segment in &monitor.segments {
            check()?;
            let retained = installed.is_some_and(|next| next.segments
                .binary_search_by_key(&segment.segment, |item| item.segment).is_ok());
            if !retained {
                fs::remove_file(segment_input(root, segment))?;
            }
        }
    }
    // Each staging pass filters its input inventory in publication order.
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=png_cleanup_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
    #[cfg(feature = "dev-log")]
    let (cleanup_start, mut removed) = (std::time::Instant::now(), 0_usize);
    let mut kept = staged.images.iter().peekable();
    for (index, image) in staged.image_decisions.images.iter().enumerate() {
        check()?;
        if kept.next_if(|next| next.file == image.file).is_none() {
            let canonical = root.join(&image.file);
            fs::remove_file(&canonical)?;
            #[cfg(feature = "dev-log")]
            { removed += 1; }
            if staged.image_decisions.published_flags[index] & !ImageDecisions::REFERENCED == image_flag(false) {
                remove_file_if_present(&canonical.with_extension("png.pending"))?;
            }
        }
    }
    let decisions = &staged.image_decisions;
    let cleanup = |image: &str, flags: u8| -> io::Result<()> {
        if flags & !ImageDecisions::REFERENCED != image_flag(false) { return Ok(()); }
        let canonical = root.join(image);
        remove_file_if_present(&canonical)?;
        remove_file_if_present(&canonical.with_extension("png.pending"))
    };
    for (image, flags) in &decisions.resident {
        check()?;
        cleanup(image, *flags)?;
    }
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("stop", "phase=png_cleanup_end qpc={:?} inventory={} kept={} removed={removed} resident={} elapsed_us={}",
        super::clock::qpc().ok(), decisions.images.len(), staged.images.len(), decisions.resident.len(), cleanup_start.elapsed().as_micros());
    check()
}

/// Only physical files can require deletion. Pick one bounded set of names
/// before removing anything, so directory mutation cannot skip a survivor.
fn cleanup_remaining_png(root: &Path, work: &Path, decisions: &ImageDecisions<'_>, before: &mut Rows,
    history: &History, source: &SourceOrder, withdrawn: &dyn Fn(FrameId) -> io::Result<bool>,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    use std::collections::BTreeMap;
    let mut after_name = String::new();
    loop {
        let mut flags = BTreeMap::<String, std::cell::Cell<u8>>::new();
        let entries = match fs::read_dir(root.join("raw/images")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut more = false;
        for entry in entries {
            check()?;
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else { continue; };
            let file = format!("raw/images/{}", name.strip_suffix(".pending").unwrap_or(&name));
            if file <= after_name || image_file_name(&file).is_err() || decisions.published_index(&file).is_some()
                || decisions.resident.contains_key(&file) { continue; }
            flags.entry(file).or_default();
            if flags.len() > ImageDecisions::RESIDENT_LIMIT { flags.pop_last(); more = true; }
        }
        let Some((last, _)) = flags.last_key_value() else { return Ok(()); };
        after_name.clone_from(last);
        #[cfg(feature = "dev-log")]
        let (chunk_begin, mut compared, mut journal_bytes) = (std::time::Instant::now(), 0_u64, 0_u64);
        visit_closed_png(root, work, history, source, withdrawn, check, &|file| flags.contains_key(file),
            &mut |file, bits| {
                let current = flags.get(file).ok_or_else(invalid)?;
                current.set(current.get() | bits);
                Ok(())
            })?;
        before.rewind_closed()?;
        let mut after = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Stills)))?;
        while let Some(row) = before.next(check)? {
            let corrected = after.next(check)?.ok_or_else(invalid)?;
            #[cfg(feature = "dev-log")]
            { compared += 1; journal_bytes += before.last_size() + after.last_size(); }
            if !matches!(row["kind"].as_str(), Some("still" | "still_dropped")) { continue; }
            for seen in [false, true] {
                if let Some(name) = still_file(&row, seen)
                    && let Some(bits) = flags.get_mut(&format!("raw/{name}")) {
                    bits.set(bits.get() | image_flag(still_file(&corrected, seen) == Some(name)));
                }
            }
        }
        if after.next(check)?.is_some() { return Err(invalid()); }
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("approval_repair", "action=overflow_compare targets={} rows={compared} journal_bytes={journal_bytes} more={more} elapsed_us={}",
            flags.len(), chunk_begin.elapsed().as_micros());
        for (file, bits) in flags {
            check()?;
            if bits.into_inner() == image_flag(false) {
                let canonical = root.join(file);
                remove_file_if_present(&canonical)?;
                remove_file_if_present(&canonical.with_extension("png.pending"))?;
            }
        }
        if !more { return Ok(()); }
    }
}

fn still_file(row: &serde_json::Value, seen: bool) -> Option<&str> {
    let before = row["file"].as_str();
    if seen { row["seen_file"].as_str().or_else(|| (row["seen_outcome"]["kind"] == "saved").then_some(before).flatten()) }
    else { before }
}

pub(super) fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Shared live/sealed provenance shape. Elevated legacy rows intentionally do
/// not require ordinary admission, generation, timestamp or FrameId fields.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ImageProvenance {
    pub file: String,
    pub evidence: ImageEvidence,
}
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum ImageEvidence {
    Capture { source: SelectedSourceKind, captured: SessionTimeUs, id: crate::protocol::FrameId, admission: crate::protocol::AdmissionEpoch,
        bounds: crate::package::revocation::timeline::Bounds },
    LegacyElevated { published: bool },
}
impl ImageProvenance {
    pub fn parse(row: &serde_json::Value) -> io::Result<Self> {
        let file = row["file"].as_str().ok_or_else(invalid)?;
        let relative = crate::package::raw_relative(file).ok_or_else(invalid)?;
        if !matches!(ArtifactKind::from_journal_file(relative), Some(ArtifactKind::StillImage(_))) { return Err(invalid()); }
        let source: SelectedSourceKind = serde_json::from_value(row["capture_source"].clone()).map_err(io::Error::other)?;
        let legacy = source == SelectedSourceKind::Elevated
            && ["frame_id", "admission_epoch", "source_t_us"].iter().all(|field| row.get(*field).is_none());
        let evidence = if legacy {
            ImageEvidence::LegacyElevated { published: row["published"].as_bool().ok_or_else(invalid)? }
        } else {
            if (source == SelectedSourceKind::Elevated || !row["approval_generation"].is_null())
                && row["approval_generation"].as_u64().is_none_or(|value| value == 0) { return Err(invalid()); }
            let captured = SessionTimeUs(row["source_t_us"].as_i64().ok_or_else(invalid)?);
            ImageEvidence::Capture { source, captured,
                id: serde_json::from_value(row["frame_id"].clone()).map_err(io::Error::other)?,
                admission: serde_json::from_value(row["admission_epoch"].clone()).map_err(io::Error::other)?,
                bounds: capture_bounds(captured,
                    serde_json::from_value(row["source_uncertainty_us"].clone()).map_err(io::Error::other)?)?,
            }
        };
        Ok(Self { file: file.to_owned(), evidence })
    }
}

/// The PNG owner's durable intents cover files that never acquired a still
/// row, including a failed publication's pending file. No filename is used to
/// guess source kind or authorization.
fn closed_image_history<'a>(root: &Path, domains: crate::package::revocation::domains::Domains,
    source: &SourceOrder, directory: &Path, images: &'a [crate::package::metadata::ImageFile], withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, check: &dyn Fn() -> io::Result<()>)
    -> io::Result<(History, ImageDecisions<'a>)> {
    #[cfg(feature = "dev-log")]
    let history_start = std::time::Instant::now();
    let history = History::closed(domains, source, directory, check)?;
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("approval_repair", "action=closed_history revision={} elapsed_us={}", source.revision(), history_start.elapsed().as_micros());
    let decisions = closed_png_decisions(root, directory, &history, source, images, withdrawn, check)?;
    Ok((history, decisions))
}

fn closed_png_decisions<'a>(root: &Path, directory: &Path, history: &History,
    source: &crate::package::revocation::journal::SourceOrder, images: &'a [crate::package::metadata::ImageFile],
    withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, check: &dyn Fn() -> io::Result<()>) -> io::Result<ImageDecisions<'a>> {
    let mut decisions = ImageDecisions::new(images);
    visit_closed_png(root, directory, history, source, withdrawn, check, &|_| true,
        &mut |file, flags| decisions.mark(file, flags))?;
    Ok(decisions)
}

fn visit_closed_png(root: &Path, directory: &Path, history: &History, source: &SourceOrder,
    withdrawn: &dyn Fn(FrameId) -> io::Result<bool>, check: &dyn Fn() -> io::Result<()>,
    selected: &dyn Fn(&str) -> bool, apply: &mut dyn FnMut(&str, u8) -> io::Result<()>) -> io::Result<()> {
    use crate::package::revocation::{history::PermissionBatch, journal::CHUNK_RECORDS};
    let proof = root.join("raw/image_provenance.jsonl");
    if !proof.try_exists()? {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("approval_repair", "action=closed_png revision={} provenance=absent", source.revision());
        return Ok(());
    }
    #[cfg(feature = "dev-log")]
    let (begin, mut selection, mut scanned, mut bytes, mut accepted, mut requests) =
        (std::time::Instant::now(), std::time::Duration::ZERO, 0_u64, 0_u64, 0_u64, 0_u64);
    let mut rows = Rows::open(&proof)?;
    let mut pending_digest: Option<(String, u8)> = None;
    let mut mark = |file: String, allowed| -> io::Result<()> {
        if let Some((previous, bits)) = &mut pending_digest && *previous == file {
            *bits |= image_flag(allowed);
        } else if let Some((previous, bits)) = pending_digest.replace((file, image_flag(allowed))) {
            apply(&previous, bits)?;
        }
        Ok(())
    };
    let mut read = || -> io::Result<Option<(String, ImageEvidenceDecision)>> {
        #[cfg(feature = "dev-log")]
        let start = std::time::Instant::now();
        let item = loop {
            let Some(value) = rows.next(check)? else {
                #[cfg(feature = "dev-log")]
                { selection += start.elapsed(); }
                return Ok(None);
            };
            #[cfg(feature = "dev-log")]
            { scanned += 1; bytes += rows.last_size(); }
            let item = ImageProvenance::parse(&value)?;
            if selected(&item.file) { break item; }
        };
        let decision = image_evidence_decision(&item, &mut |id| withdrawn(id))?;
        #[cfg(feature = "dev-log")]
        {
            accepted += 1;
            requests += u64::from(matches!(&decision, ImageEvidenceDecision::Capture(_)));
            selection += start.elapsed();
        }
        Ok(Some((item.file, decision)))
    };
    let mut next = read()?;
    let mut uses = Vec::new();
    while let Some((file, decision)) = next.take() {
        let request = match decision {
            ImageEvidenceDecision::Known(allowed) => { mark(file, allowed)?; next = read()?; continue; }
            ImageEvidenceDecision::Ignore => { next = read()?; continue; }
            ImageEvidenceDecision::Capture(request) => request,
        };
        let domain = history.domain(request.epoch, request.source)?;
        if let Some(allowed) = history.inline_capture(domain, request.bounds)? {
            mark(file, allowed)?;
            next = read()?;
            continue;
        }
        next = Some((file, decision));
        source.with_resolved(domain.epoch, &directory.join("png-resolved"), check, |ordered| {
            loop {
                let mut seeds = Vec::new();
                while uses.len() < CHUNK_RECORDS {
                    let Some((_, decision)) = &next else { break; };
                    if let ImageEvidenceDecision::Capture(request) = decision {
                        if request.epoch != domain.epoch { break; }
                        seeds.push(Permission::Capture(request.bounds));
                    }
                    uses.push(next.take().expect("current PNG occurrence"));
                    next = read()?;
                }
                if uses.is_empty() { break; }
                let batch = if seeds.is_empty() { None } else {
                    Some(PermissionBatch::build(domain, Some(ordered), seeds, check)?)
                };
                for (file, decision) in uses.drain(..) {
                    check()?;
                    let allowed = match decision {
                        ImageEvidenceDecision::Known(value) => value,
                        ImageEvidenceDecision::Capture(request) => batch.as_ref().ok_or_else(invalid)?
                            .permits(request.epoch, request.source, Permission::Capture(request.bounds))?,
                        ImageEvidenceDecision::Ignore => continue,
                    };
                    mark(file, allowed)?;
                }
            }
            Ok(())
        })?;
    }
    if let Some((file, bits)) = pending_digest { apply(&file, bits)?; }
    #[cfg(feature = "dev-log")]
    crate::devlog::devlog!("approval_repair", "action=closed_png revision={} provenance=present rows={scanned} bytes={bytes} selected={accepted} requests={requests} selection_us={} permission_and_mark_us={}",
        source.revision(), selection.as_micros(), begin.elapsed().saturating_sub(selection).as_micros());
    Ok(())
}

enum ImageEvidenceDecision { Known(bool), Capture(CaptureRequest), Ignore }
fn image_evidence_decision(occurrence: &ImageProvenance,
    withdrawn: &mut impl FnMut(FrameId) -> io::Result<bool>) -> io::Result<ImageEvidenceDecision> {
    Ok(match occurrence.evidence {
        ImageEvidence::LegacyElevated { published: true } => ImageEvidenceDecision::Known(true),
        ImageEvidence::LegacyElevated { published: false } => ImageEvidenceDecision::Ignore,
        ImageEvidence::Capture { source, id, admission, bounds, .. } => {
            if withdrawn(id)? { ImageEvidenceDecision::Known(false) }
            else { ImageEvidenceDecision::Capture(CaptureRequest { epoch: admission.0, source, bounds }) }
        }
    })
}
/// The same two monotonic digest bits, plus bounded traversal coverage. A
/// successful deletion decision requires every capture use's admission to have
/// been visited exactly once; an unknown admission is not silently discarded.
#[cfg(test)]
pub(super) struct ImageDecision {
    flags: u8, expected: u64, covered: u64, last_epoch: Option<u64>,
}
#[cfg(test)]
impl ImageDecision {
    pub(super) fn include(&mut self, next: Self) -> io::Result<()> {
        let epoch = next.last_epoch.ok_or_else(invalid)?;
        if self.expected != next.expected || self.last_epoch.is_some_and(|last| last >= epoch) { return Err(invalid()); }
        self.covered = self.covered.checked_add(next.covered).ok_or_else(invalid)?;
        if self.covered > self.expected { return Err(invalid()); }
        self.flags |= next.flags; self.last_epoch = Some(epoch);
        Ok(())
    }
    pub(super) fn revoked(self) -> io::Result<bool> {
        if self.covered != self.expected {
            return Err(technical_error(io::ErrorKind::InvalidData, "PNG uses have an unknown or mismatched admission"));
        }
        Ok(self.flags == 2)
    }
}
/// Scan one digest inside ONE already resolved admission. The caller visits
/// domains in their existing increasing order, includes each result, and calls
/// revoked only after the complete successful traversal. A None domain supplies
/// the initial coverage/known-elevated facts, including the no-domain case.
/// Source/resolved sorts stay outside the bounded occurrence-chunk loop.
#[cfg(test)]
pub(super) fn image_decisions(root: &Path, file: &str,
    stills: crate::package::journal::ReadablePrefix,
    provenance: Option<crate::package::journal::ReadablePrefix>, unfinished: &[ImageProvenance],
    domain: Option<crate::package::revocation::domains::Domain>,
    ordered: Option<&crate::package::revocation::journal::Ordered>,
    withdrawn: impl FnMut(FrameId) -> io::Result<bool>, check: &dyn Fn() -> io::Result<()>) -> io::Result<ImageDecision> {
    image_decisions_with(root, file, stills, provenance, unfinished, domain, |requests| {
        let domain = domain.ok_or_else(invalid)?;
        let seeds = requests.iter().map(|request| Permission::Capture(request.bounds)).collect::<Vec<_>>();
        let batch = crate::package::revocation::history::PermissionBatch::build(domain, ordered, seeds, check)?;
        requests.iter().map(|request| batch.permits(request.epoch, request.source, Permission::Capture(request.bounds))).collect()
    }, withdrawn, check)
}
/// One digest, reduced by the same two monotonic bits. Permission requests use
/// the existing bounded record chunk, not a reducer pass for each occurrence.
/// No result escapes until every journal/current use and final check succeeds.
#[cfg(test)]
fn image_decisions_with(root: &Path, file: &str,
    stills: crate::package::journal::ReadablePrefix,
    provenance: Option<crate::package::journal::ReadablePrefix>,
    unfinished: &[ImageProvenance],
    domain: Option<crate::package::revocation::domains::Domain>,
    mut permits: impl FnMut(&[CaptureRequest]) -> io::Result<Vec<bool>>,
    mut withdrawn: impl FnMut(FrameId) -> io::Result<bool>,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<ImageDecision> {
    image_file_name(file)?;
    let mut flags = 0_u8;
    let mut expected = 0_u64;
    let mut covered = 0_u64;
    let mut requests = Vec::new();
    let mut flush = |requests: &mut Vec<CaptureRequest>, flags: &mut u8| -> io::Result<()> {
        if requests.is_empty() { return Ok(()); }
        let answers = permits(requests)?;
        if answers.len() != requests.len() { return Err(invalid()); }
        for allowed in answers { *flags |= image_flag(allowed); }
        requests.clear();
        Ok(())
    };
    let mut record = |decision: ImageEvidenceDecision| -> io::Result<()> {
        match decision {
            ImageEvidenceDecision::Known(allowed) => flags |= image_flag(allowed),
            ImageEvidenceDecision::Capture(request) => {
                expected = expected.checked_add(1).ok_or_else(invalid)?;
                if domain.is_some_and(|domain| domain.epoch == request.epoch && domain.source == request.source) {
                    covered = covered.checked_add(1).ok_or_else(invalid)?;
                    requests.push(request);
                    if requests.len() == crate::package::revocation::journal::CHUNK_RECORDS { flush(&mut requests, &mut flags)?; }
                }
            }
            ImageEvidenceDecision::Ignore => {}
        }
        Ok(())
    };
    let mut rows = Rows::prefix(&path(root, ArtifactKind::Journal(StreamId::Stills)), stills.rows, stills.bytes)?;
    let relative = file.strip_prefix("raw/").ok_or_else(invalid)?;
    while let Some(row) = rows.next(check)? {
        if row["file"].as_str() == Some(relative) || row["seen_file"].as_str() == Some(relative) {
            if let Some(uses) = still_uses(&row, &|name| name == relative, &mut withdrawn)? {
                for (name, request) in [(uses.before_file, uses.before), (uses.seen_file, uses.seen)] {
                    if name.as_deref() == Some(relative) {
                        record(request.map_or(ImageEvidenceDecision::Known(false), ImageEvidenceDecision::Capture))?;
                    }
                }
            }
        }
    }
    if let Some(prefix) = provenance {
        let mut rows = Rows::prefix(&root.join("raw/image_provenance.jsonl"), prefix.rows, prefix.bytes)?;
        while let Some(row) = rows.next(check)? {
            let occurrence = ImageProvenance::parse(&row)?;
            if occurrence.file == file { record(image_evidence_decision(&occurrence, &mut withdrawn)?)?; }
        }
    }
    for occurrence in unfinished {
        check()?;
        if occurrence.file == file { record(image_evidence_decision(&occurrence, &mut withdrawn)?)?; }
    }
    drop(record);
    flush(&mut requests, &mut flags)?;
    check()?;
    Ok(ImageDecision { flags, expected, covered, last_epoch: domain.map(|domain| domain.epoch) })
}
fn image_flag(allowed: bool) -> u8 { if allowed { 1 } else { 2 } }
pub(super) fn image_file_name(file: &str) -> io::Result<&std::ffi::OsStr> {
    let raw = crate::package::raw_relative(file).ok_or_else(invalid)?;
    if !matches!(ArtifactKind::from_journal_file(raw), Some(ArtifactKind::StillImage(_))) { return Err(invalid()); }
    Path::new(file).file_name().ok_or_else(invalid)
}

/// Permission outcomes and an emitted-row reference bit share each digest record.
/// Published images use one byte per entry in the frozen inventory. Other
/// digests use a bounded map. Overflow is resolved against physical PNG names at install.
pub(super) struct ImageDecisions<'a> {
    images: &'a [crate::package::metadata::ImageFile],
    published_flags: Vec<u8>,
    overflow: bool,
    resident: std::collections::BTreeMap<String, u8>,
}
impl<'a> ImageDecisions<'a> {
    const RESIDENT_LIMIT: usize = 1024;

    fn new(images: &'a [crate::package::metadata::ImageFile]) -> Self {
        Self { images, published_flags: vec![0; images.len()], overflow: false, resident: Default::default() }
    }
    fn published_index(&self, file: &str) -> Option<usize> {
        self.images.binary_search_by(|image| image.file.as_str().cmp(file)).ok()
    }
    #[cfg(test)]
    fn flags(&self, file: &str) -> io::Result<u8> {
        if let Some(index) = self.published_index(file) { return Ok(self.published_flags[index]); }
        if let Some(flags) = self.resident.get(file) { return Ok(*flags); }
        image_file_name(file)?;
        if self.overflow { return Err(invalid()); }
        Ok(0)
    }
    #[cfg(test)]
    pub(super) fn record(&mut self, file: &str, allowed: bool) -> io::Result<()> {
        self.mark(file, image_flag(allowed))
    }
    fn mark(&mut self, file: &str, bits: u8) -> io::Result<()> {
        if let Some(index) = self.published_index(file) {
            self.published_flags[index] |= bits;
            return Ok(());
        }
        if let Some(flags) = self.resident.get_mut(file) {
            *flags |= bits;
            return Ok(());
        }
        if self.resident.len() < Self::RESIDENT_LIMIT {
            image_file_name(file)?;
            self.resident.insert(file.to_owned(), bits);
            return Ok(());
        }
        image_file_name(file)?;
        self.overflow = true;
        Ok(())
    }
    fn record_row(&mut self, row: &serde_json::Value, flags: std::collections::BTreeMap<String, u8>) -> io::Result<()> {
        for field in ["file", "seen_file"] {
            if let Some(file) = row[field].as_str() {
                let file = format!("raw/{file}");
                if let Some(index) = self.published_index(&file) {
                    self.published_flags[index] |= Self::REFERENCED;
                } else {
                    // Reference counts apply only to the frozen inventory.
                    image_file_name(&file)?;
                }
            }
        }
        for (file, bits) in flags { self.mark(&file, bits)?; }
        Ok(())
    }
    const REFERENCED: u8 = 4;
    #[cfg(test)]
    fn revoked(&self, file: &str) -> io::Result<bool> {
        Ok(self.flags(file)? & !Self::REFERENCED == image_flag(false))
    }
    fn inventory<'image>(&self, images: impl Iterator<Item = Cow<'image, crate::package::metadata::ImageFile>>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Vec<crate::package::metadata::ImageFile>> {
        let mut kept = Vec::new();
        // The sealed input is an ordered subset of the original closed inventory.
        let mut input = images.peekable();
        for (original, &flags) in self.images.iter().zip(&self.published_flags) {
            check()?;
            if input.peek().is_none() { break; }
            let Some(image) = input.next_if(|image| image.file == original.file) else { continue; };
            if flags & Self::REFERENCED == 0 || flags & !Self::REFERENCED == image_flag(false) { continue; }
            kept.push(image.into_owned());
        }
        if input.peek().is_some() { return Err(invalid()); }
        Ok(kept)
    }
}

#[cfg(test)]
pub(super) fn fixture_install_withdrawal(root: &Path, summary: SegmentSummary, batch: &PermissionBatch,
    accepted: &super::live_repair::Withdrawals, mut still: serde_json::Value) {
    let frames = path(root, ArtifactKind::Journal(StreamId::Frames));
    let stills = path(root, ArtifactKind::Journal(StreamId::Stills));
    let mut row = Rows::open(&frames).unwrap().next(&|| Ok(())).unwrap().unwrap();
    let frame: Frame = serde_json::from_value(row.clone()).unwrap();
    assert!(retained_with(&frame, &summary, (0, summary.local_end_100ns),
        &mut |epoch, source, request| batch.permits(epoch, source, request), &|| Ok(())).unwrap().is_none());
    withdraw_frame(&mut row).unwrap();
    let file = still["file"].as_str().unwrap().to_owned();
    let image = root.join("raw").join(&file);
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(&image, b"shared").unwrap();
    fs::write(&stills, format!("{still}\n")).unwrap();
    let mut decisions = ImageDecisions::new(&[]);
    correct_still_row(&mut still,
        &mut |epoch, source, bounds| batch.permits(epoch, source, Permission::Capture(bounds)),
        &mut |id| Ok(accepted.contains(id)), &mut |name, allowed| decisions.record(name, allowed)).unwrap();
    let stage = root.join("staged");
    fs::create_dir_all(stage.join("raw")).unwrap();
    for (stream, value) in [(StreamId::Frames, row), (StreamId::Stills, still)] {
        fs::write(path(&stage, ArtifactKind::Journal(stream)), format!("{value}\n")).unwrap();
    }
    let media = path(root, ArtifactKind::VideoSegment { monitor: summary.monitor, segment: summary.segment });
    let mut original = super::video::empty_summary(summary.monitor, 10, false);
    original.segments.push(summary);
    let staged = Staged { root: stage, video: Vec::new(), streams: Default::default(), images: Vec::new(), image_decisions: decisions };
    install(root, &staged, &[original], &|| Ok(())).unwrap();
    let installed = |path| serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap();
    let row = installed(frames);
    assert_eq!(row["encoded"], false);
    assert!(row["frame_id"].is_null() && !media.try_exists().unwrap());
    let still = installed(stills);
    assert!(still["file"].is_null() && still["frame"].is_null());
    assert_eq!(still["seen_file"], file);
    assert_eq!(still["seen_frame"]["source_t_us"], 320);
    assert_eq!(fs::read(image).unwrap(), b"shared");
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
        let (domains, sources) = image_fixture_sources(directory, excluded);
        History::closed(domains, &sources, &directory.join("index"), &|| Ok(())).unwrap()
    }
    fn image_fixture_sources(directory: &Path, excluded: bool)
        -> (crate::package::revocation::domains::Domains, crate::package::revocation::journal::SourceOrder) {
        image_fixture_events(directory, &[(0, true), (10000, !excluded), (20000, true)])
    }
    fn image_fixture_events(directory: &Path, events: &[(i64, bool)])
        -> (crate::package::revocation::domains::Domains, crate::package::revocation::journal::SourceOrder) {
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
        let domains = crate::package::revocation::domains::Domains::build(&context, &clock, &|| Ok(())).unwrap();
        let owner = Owner::<Observation>::start(directory.join("evidence.jsonl"), |_| {}).unwrap();
        for &(at, allowed) in events {
            let bounds = Bounds::new(SessionTimeUs(at), SessionTimeUs(at)).unwrap();
            assert!(owner.recorder().append(Observation { evidence: Evidence { revision: 0,
                scope: if allowed { Scope::Admission(1) } else { Scope::Attempt }, bounds,
                received: SessionTimeUs(at), eligibility: if allowed { Eligibility::Allowed } else { Eligibility::Unknown }, settled_by: None },
                approval_generation: allowed.then_some(1),
                observation: if allowed { ObservationKind::Snapshot { ordinary_permission: Some(bounds) } } else { ObservationKind::Foreground } }));
        }
        let sources = owner.seal().unwrap().sources(&directory.join("sources")).unwrap();
        (domains, sources)
    }
    #[test]
    fn closed_png_history_requires_every_ordinary_use_before_releasing_decisions() {
        let run = |epoch: u64| {
            let dir = Directory::new();
            fs::create_dir(dir.0.join("raw")).unwrap();
            let file = format!("raw/images/{}.png", "a".repeat(64));
            let rejected = serde_json::json!({"seq":1,"file":file,"capture_source":"ordinary","approval_generation":1,
                "frame_id":{"monitor":0,"epoch":1,"sequence":1},"admission_epoch":epoch,"source_t_us":15000});
            let elevated = serde_json::json!({"seq":2,"file":file,"capture_source":"elevated","published":true});
            fs::write(dir.0.join("raw/image_provenance.jsonl"), format!("{rejected}\n{elevated}\n")).unwrap();
            let (domains, source) = image_fixture_sources(&dir.0, true);
            let result = closed_image_history(&dir.0, domains, &source, &dir.0.join("index"), &[], &|_| Ok(false), &|| Ok(()));
            assert!(!dir.0.join("index/epoch-1").exists());
            result.map(|(_, decisions)| decisions.flags(&file).unwrap())
        };
        assert_eq!(run(1).unwrap(), image_flag(false) | image_flag(true));
        assert_eq!(run(2).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
    #[test]
    fn fragmented_closed_media_reads_ordered_evidence_without_creating_an_index() {
        let dir = Directory::new();
        fs::create_dir(dir.0.join("raw")).unwrap();
        let (domains, source) = image_fixture_events(&dir.0,
            &[(0, true), (10000, false), (20000, true), (30000, false), (40000, true)]);
        let index = dir.0.join("index");
        let history = History::closed(domains, &source, &index, &|| Ok(())).unwrap();
        assert!(!index.join("1.idx").exists());
        let domain = history.domain(1, SelectedSourceKind::Ordinary).unwrap();
        let display = |lo, hi| Permission::Display(Span::new(SessionTimeUs(lo), SessionTimeUs(hi)).unwrap());
        let capture = |at| Permission::Capture(Bounds::new(SessionTimeUs(at), SessionTimeUs(at)).unwrap());
        let work = index.join("video-resolved");
        let batch = history.permission_batch(domain, vec![capture(25000), display(26000, 27000), capture(35000)],
            &|| Ok(()), |seeds| source.with_resolved(1, &work, &|| Ok(()), |ordered|
                PermissionBatch::build(domain, Some(ordered), seeds, &|| Ok(())))).unwrap();
        assert!(!batch.permits(1, domain.source, capture(5000)).unwrap());
        assert!(batch.permits(1, domain.source, display(20000, 30000)).unwrap());
        assert!(!batch.permits(1, domain.source, capture(30000)).unwrap());
        assert!(!batch.permits(1, domain.source, display(25000, 35000)).unwrap());
        assert!(!work.exists());
        let file = format!("raw/images/{}.png", "a".repeat(64));
        let times = [35000, 25000, 15000];
        let mut bytes = Vec::new();
        for (i, time) in times.into_iter().enumerate() {
            let seq = i + 1;
            let row = serde_json::json!({"seq":seq,"file":file,"capture_source":"ordinary","approval_generation":1,
                "frame_id":{"monitor":0,"epoch":1,"sequence":seq},"admission_epoch":1,"source_t_us":time});
            serde_json::to_writer(&mut bytes, &row).unwrap();
            bytes.push(b'\n');
        }
        fs::write(dir.0.join("raw/image_provenance.jsonl"), bytes).unwrap();
        let decisions = closed_png_decisions(&dir.0, &index, &history, &source, &[], &|_| Ok(false), &|| Ok(())).unwrap();
        assert_eq!(decisions.flags(&file).unwrap(), image_flag(false) | image_flag(true));
        assert!(!index.join("png-resolved").exists());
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
    fn png_capture_uses_the_original_stamp_even_without_video() {
        for source in [SelectedSourceKind::Ordinary, SelectedSourceKind::Elevated] {
            for published in [false, true] {
                let mut row = serde_json::json!({"seq":1,"file":format!("raw/images/{}.png", "a".repeat(64)),
                    "capture_source":source,"approval_generation":1,"published":published,
                    "frame_id":{"monitor":1,"epoch":1,"sequence":5},"admission_epoch":3,
                    "source_t_us":75,"recv_t_us":115,"source_uncertainty_us":2});
                let parsed = ImageProvenance::parse(&row).unwrap();
                let ImageEvidence::Capture { id, captured, .. } = parsed.evidence else { panic!("missing capture"); };
                assert_eq!(captured, SessionTimeUs(75));
                let ImageEvidenceDecision::Capture(request) = image_evidence_decision(&parsed, &mut |_| Ok(false)).unwrap()
                    else { panic!("missing permission request"); };
                assert_eq!((request.epoch, request.source), (3, source));
                assert_eq!((request.bounds.earliest.0, request.bounds.latest.0), (73, 77));
                assert!(matches!(image_evidence_decision(&parsed, &mut |candidate| Ok(candidate == id)),
                    Ok(ImageEvidenceDecision::Known(false))));
                row.as_object_mut().unwrap().remove("source_t_us");
                assert!(ImageProvenance::parse(&row).is_err());
            }
        }
    }

    #[test]
    fn journal_image_decision_preserves_shared_published_and_unfinished_uses() {
        let dir = Directory::new(); fs::create_dir(dir.0.join("raw")).unwrap();
        let file = format!("raw/images/{}.png", "a".repeat(64));
        fs::write(path(&dir.0, ArtifactKind::Journal(StreamId::Stills)), b"").unwrap();
        let stills = crate::package::journal::ReadablePrefix { rows: 0, bytes: 0 };
        let ordinary = serde_json::json!({"seq":1,"file":file,"capture_source":"ordinary","approval_generation":1,
            "frame_id":{"monitor":0,"epoch":1,"sequence":1},"admission_epoch":1,"source_t_us":10});
        let failed_elevated = serde_json::json!({"seq":2,"file":file,"capture_source":"elevated","published":false});
        let published_elevated = serde_json::json!({"seq":3,"file":file,"capture_source":"elevated","published":true});
        let mut bytes = format!("{ordinary}\n{failed_elevated}\n").into_bytes();
        let prefix = crate::package::journal::ReadablePrefix { rows: 2, bytes: bytes.len() as u64 };
        bytes.extend(format!("{published_elevated}\n").as_bytes());
        fs::write(dir.0.join("raw/image_provenance.jsonl"), &bytes).unwrap();
        let domain = crate::package::revocation::domains::Domain { epoch: 1, source: SelectedSourceKind::Ordinary,
            span: Span { start: SessionTimeUs(0), end: SessionTimeUs(100) } };
        let decision = |prefix, unfinished: Vec<ImageProvenance>| image_decisions_with(&dir.0, &file, stills, Some(prefix), &unfinished,
            Some(domain), |requests| Ok(vec![false; requests.len()]), |_| Ok(false), &|| Ok(())).unwrap().revoked().unwrap();
        assert!(decision(prefix, Vec::new()), "failed elevated intent does not protect the digest");
        assert!(!decision(crate::package::journal::ReadablePrefix { rows: 3, bytes: bytes.len() as u64 }, Vec::new()));
        assert!(!decision(prefix, vec![ImageProvenance { file: file.clone(), evidence: ImageEvidence::LegacyElevated { published: true } }]));
        assert!(image_decisions_with(&dir.0, &file, stills, Some(prefix), &[], Some(domain),
            |_| Err(io::Error::other("evidence read failed")), |_| Ok(false), &|| Ok(())).is_err());
        assert_eq!(fs::read_dir(dir.0.join("raw")).unwrap().count(), 2, "no image state files");
    }
    #[test]
    fn image_batches_require_complete_admission_coverage_and_keep_bounded_requests() {
        let dir = Directory::new(); fs::create_dir(dir.0.join("raw")).unwrap();
        let file = format!("raw/images/{}.png", "b".repeat(64));
        fs::write(path(&dir.0, ArtifactKind::Journal(StreamId::Stills)), b"").unwrap();
        let prefix = crate::package::journal::ReadablePrefix { rows: 0, bytes: 0 };
        let ordinary = |epoch, sequence| ImageProvenance { file: file.clone(), evidence: ImageEvidence::Capture { source: SelectedSourceKind::Ordinary, captured: SessionTimeUs(10),
            id: serde_json::from_value(serde_json::json!({"monitor":0,"epoch":1,"sequence":sequence})).unwrap(),
            admission: AdmissionEpoch(epoch), bounds: Bounds { earliest: SessionTimeUs(10), latest: SessionTimeUs(10) } } };
        let count = crate::package::revocation::journal::CHUNK_RECORDS + 3;
        let mut uses = (0..count).map(|i| ordinary(1, i + 1)).collect::<Vec<_>>();
        uses.push(ordinary(2, count + 1));
        let domain = |epoch| crate::package::revocation::domains::Domain { epoch,
            span: Span { start: SessionTimeUs(0), end: SessionTimeUs(100) }, source: SelectedSourceKind::Ordinary };
        let chunks = std::cell::Cell::new(0);
        let scan = |epoch: Option<u64>| image_decisions_with(&dir.0, &file, prefix, None, &uses, epoch.map(domain), |requests| {
            assert!(requests.len() <= crate::package::revocation::journal::CHUNK_RECORDS);
            chunks.set(chunks.get() + 1);
            Ok(vec![false; requests.len()])
        }, |_| Ok(false), &|| Ok(())).unwrap();
        assert!(scan(Some(1)).revoked().is_err(), "unknown/unvisited admission must not become deletion");
        assert_eq!(chunks.replace(0), 2, "many uses share bounded reducer batches");
        let mut decision = scan(None);
        assert_eq!(chunks.get(), 0, "coverage-only scan does not run permission reduction");
        decision.include(scan(Some(1))).unwrap();
        decision.include(scan(Some(2))).unwrap();
        assert!(decision.revoked().unwrap());
        let mut repeated = scan(Some(1));
        assert!(repeated.include(scan(Some(1))).is_err(), "same domain cannot account for another domain's uses");
        assert!(image_decisions_with(&dir.0, &file, prefix, None, &uses, Some(domain(1)),
            |_| Ok(Vec::new()), |_| Ok(false), &|| Ok(())).is_err(), "short answer list cannot certify coverage");
        let elevated = [ImageProvenance { file: file.clone(), evidence: ImageEvidence::LegacyElevated { published: true } }];
        let elevated_only = image_decisions(&dir.0, &file, prefix, None, &elevated, None, None, |_| Ok(false), &|| Ok(())).unwrap();
        assert!(!elevated_only.revoked().unwrap());
        // A failure in a later chunk is not a partial successful deletion.
        let calls = std::cell::Cell::new(0);
        assert!(image_decisions_with(&dir.0, &file, prefix, None, &uses, Some(domain(1)), |requests| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 { Err(io::Error::other("late batch failure")) } else { Ok(vec![false; requests.len()]) }
        }, |_| Ok(false), &|| Ok(())).is_err());
    }
    mod minute {
        use super::*;
        use crate::package::journal::JournalFile;
        use crate::platform::windows::context::{BanSnapshot, FramePolicy, identity::WindowProcess};
        use crate::protocol::{QpcTick, WindowId, ipc::ProcessInstance};
        use crate::session::AdmissionBoundary;
        use std::num::NonZeroU32;
        use serde_json::{Value, json};

        fn gap(start: i64, end: i64) -> BanSnapshot {
            let policy = FramePolicy::default();
            let window = WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
                process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 } };
            let boundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) };
            let _ = policy.publish(Some(window), SessionTimeUs(0), boundary, false);
            policy.fixture_foreground_change(SessionTimeUs(start));
            let _ = policy.publish(Some(window), SessionTimeUs(end), boundary, false);
            policy.fixture_bans()
        }

        fn row(t: i64, trigger: &str, role: &str) -> Value {
            let file = format!("images/{}.png", "a".repeat(64));
            json!({"kind":"still","trigger":trigger,"role":role,"admission_epoch":1,
                "frame":{"id":{"monitor":0,"epoch":1,"sequence":t},"capture_source":"ordinary",
                    "source_t_us":t,"recv_t_us":t,"source_uncertainty_us":null},
                "source_t_us":t,"file":file,"frame_obs_id":t,
                "settled_confirmed_t_us":t+520_000,
                "outcome":{"kind":"saved","image":file,"deduplicated":false}})
        }

        fn append(w: &mut JournalFile, t: i64, mut r: Value) {
            w.append_verified(SessionTimeUs(t), &mut r).unwrap();
        }

        fn sweep(w: JournalFile, now: i64, bans: &BanSnapshot) -> (JournalFile, SweepStats) {
            let mut stats = SweepStats::default();
            let w = sweep_settled(w, SessionTimeUs(now), bans, &|| Ok(()), &mut stats).unwrap();
            (w, stats)
        }

        #[test]
        fn r17_settled_gap_minute_exact_age_and_rewrite() {
            let dir = Directory::new();
            let file = dir.0.join("stills.jsonl");
            let mut w = JournalFile::create(StreamId::Stills, file.clone()).unwrap();
            for (trigger, role) in [("next","image"), ("settled","image"), ("final","final_save_settled"),
                ("final","image"), ("pre_action","before")] {
                append(&mut w, 10, row(100, trigger, role));
            }
            let bans = gap(500_099, 500_100);
            let (w, a) = sweep(w, 60_500_099, &bans);
            assert_eq!((a.checked, w.settled_cursor().unwrap().1.rows), (0,1));
            let (w, b) = sweep(w, 60_500_100, &bans);
            assert_eq!((b.checked, b.dropped), (0,0));
            let (mut w, c) = sweep(w, 60_500_101, &bans);
            assert_eq!((c.checked,c.dropped,w.rewrite_version()), (2,2,1));
            append(&mut w, 11, row(100, "settled", "image"));
            let (w, d) = sweep(w, 120_500_101, &bans);
            assert!(d.relocated);
            assert_eq!((d.read,d.checked,d.dropped), (1,1,1));
            let (w, e) = sweep(w, 180_500_101, &bans);
            assert_eq!(e.read, 0);
            let summary = w.finish().unwrap();
            assert_eq!(summary.rows, 6);
            assert_eq!(summary.unavailable_by_reason.get("capture_interval_changed"), Some(&3));
            let mut r = Rows::open(&file).unwrap();
            for seq in 1..=6 {
                let v = r.next(&|| Ok(())).unwrap().unwrap();
                assert_eq!(v["seq"], seq);
                let kept = matches!(seq, 1 | 4 | 5);
                assert_eq!(v["file"].is_string(), kept);
                if !kept { assert!(v["settled_confirmed_t_us"].is_null()); }
            }
        }

        #[test]
        fn r17_settled_gap_minute_out_of_order_and_stop() {
            let dir = Directory::new();
            let mut w = JournalFile::create(StreamId::Stills, dir.0.join("stills.jsonl")).unwrap();
            for t in [100, 2_000_000, 200] { append(&mut w, 1, row(t,"settled","image")); }
            let bans = gap(2_000_500,2_000_501);
            let (w, a) = sweep(w, 61_000_000, &bans);
            assert_eq!((a.checked,a.dropped,w.settled_cursor().unwrap().1.rows),(1,0,1));
            let file = w.stills_path().to_owned();
            let through = w.finish().unwrap().settled_cursor.unwrap().1.rows;
            let mut r = Rows::open(&file).unwrap();
            let mut checks = 0;
            while let Some(mut v) = r.next(&|| Ok(())).unwrap() {
                let uses = still_uses(&v, &|_| true, &mut |_| Ok(false)).unwrap().unwrap();
                let requests = tail_requests(&v, &uses, through).unwrap();
                let quiet = requests[1].is_some();
                checks += usize::from(quiet);
                let answers = requests.map(|request| request.is_some_and(|q|
                    !bans.prohibited(AdmissionEpoch(q.epoch),q.bounds)));
                apply_tail(&mut v, uses, answers, quiet, &mut |_,_| Ok(())).unwrap();
                assert_eq!(v["kind"] == "still", v["seq"] != 2);
            }
            assert_eq!(checks,2);
        }

        #[test]
        fn r17_settled_gap_minute_pruned_snapshot() {
            for (end, checked) in [(100, 1), (101, 0)] {
                let dir = Directory::new();
                let mut w = JournalFile::create(StreamId::Stills, dir.0.join("stills.jsonl")).unwrap();
                append(&mut w, 1, row(100, "settled", "image"));
                let mut bans = BanSnapshot::default();
                bans.settled_trimmed = Some(SessionTimeUs(end));
                let (w, stats) = sweep(w, 200_000_000, &bans);
                assert_eq!((stats.checked, stats.dropped), (checked, 0));
                assert_eq!(w.finish().unwrap().settled_cursor.unwrap().1.rows, checked);
            }
        }

        #[test]
        fn r17_settled_gap_minute_long_history() {
            let dir = Directory::new();
            let file = dir.0.join("stills.jsonl");
            let mut w = JournalFile::create(StreamId::Stills, file.clone()).unwrap();
            let mut full = 0_u64;
            let mut read = 0_u64;
            let mut full_us = 0_u128;
            let mut incremental_us = 0_u128;
            let clean = BanSnapshot::default();
            for batch in 0..24_i64 {
                let base = batch*60_000_000;
                for i in 0..512 {
                    let t = base + i*100_000 + 100;
                    append(&mut w,t-1,row(t,"settled","image"));
                }
                let end = w.readable_prefix().unwrap();
                let start = std::time::Instant::now();
                let mut all = Rows::prefix(&file,end.rows,end.bytes).unwrap();
                while let Some(v) = all.next(&|| Ok(())).unwrap() {
                    let bounds = quiet_bounds(&v).unwrap().unwrap();
                    assert!(!clean.prohibited(AdmissionEpoch(1), bounds));
                    full += 1;
                }
                drop(all);
                full_us += start.elapsed().as_micros();
                let start = std::time::Instant::now();
                let (next,s) = sweep(w,base+120_000_000,&clean);
                incremental_us += start.elapsed().as_micros();
                assert_eq!((s.checked,s.read,s.dropped),(512,512,0));
                read += s.read;
                w = next;
            }
            assert_eq!((read,full),(12_288,153_600));
            let t = 24*60_000_000 + 100;
            append(&mut w,t-1,row(t,"settled","image"));
            let ban = gap(t+1,t+2);
            let start = std::time::Instant::now();
            let (w,s) = sweep(w,t+61_000_000,&ban);
            let rewrite_us = start.elapsed().as_micros();
            assert_eq!((s.read,s.checked,s.dropped),(1,1,1));
            assert_eq!(w.finish().unwrap().rows,12_289);
            eprintln!("PERF_LAST phase=settled_minute batches=24 full_rows={full} incremental_rows={read} full_us={full_us} incremental_us={incremental_us} rewrite_rows=12289 rewrite_us={rewrite_us}");
        }
    }

    #[test]
    fn r17_settled_gap_late_repair_diagnostic() {
        let file = format!("images/{}.png", "a".repeat(64));
        let original = serde_json::json!({
            "kind":"still", "trigger":"settled", "role":"image", "seq":1,
            "admission_epoch":1, "recv_t_us":10, "trigger_t_us":10,
            "source_t_us":100, "settled_confirmed_t_us":500_100,
            "file":file, "outcome":{"kind":"saved","image":file,"deduplicated":false},
            "frame":{"id":{"monitor":0,"epoch":1,"sequence":1},
                "capture_source":"ordinary","approval_generation":1,
                "recv_t_us":100,"source_t_us":100,"source_uncertainty_us":null}
        });
        let mut discrepancies = 0;
        for (case, start, end) in [
            ("before", 99_i64, 100_i64), ("frame", 100, 101),
            ("middle", 250_000, 250_001), ("last_us", 500_099, 500_100),
            ("after", 500_100, 500_101),
        ] {
            let mut row = original.clone();
            let mut queries = Vec::new();
            let mut decisions = Vec::new();
            let uses = still_uses(&row, &|_| true, &mut |_| Ok(false)).unwrap().unwrap();
            let requests = tail_requests(&row, &uses, 0).unwrap();
            assert!(requests[1].is_some());
            let answers = requests.map(|request| {
                let bounds = request.unwrap().bounds;
                queries.push((bounds.earliest.0, bounds.latest.0));
                bounds.latest.0 < start || bounds.earliest.0 >= end
            });
            apply_tail(&mut row, uses, answers, true, &mut |_, kept| { decisions.push(kept); Ok(()) }).unwrap();
            let stable = end <= 100 || start >= 500_100;
            let saved = row["kind"] == "still" && row["file"].is_string();
            let confirmed = saved && row["settled_confirmed_t_us"].is_number();
            if answers[0] && !answers[1] {
                assert!(decisions.is_empty());
                assert_eq!(row["reason"], "capture_interval_changed");
            } else { assert_eq!(decisions, [saved]); }
            assert!(!queries.is_empty());
            if confirmed != stable { discrepancies += 1; }
            eprintln!("PERF_LAST phase=settled_late case={case} ban_us=[{start},{end}) queries={queries:?} saved={saved} confirmed={confirmed} expected_stable={stable}");
            if stable { assert_eq!(row, original); }
            if case == "frame" {
                assert!(!saved);
                assert!(row["settled_confirmed_t_us"].is_null());
            }
        }
        eprintln!("PERF_LAST phase=settled_late_summary cases=5 discrepancies={discrepancies}");
        assert_eq!(discrepancies, 0);
    }

    #[test]
    fn shared_still_transform_retains_valid_seen_when_before_is_revoked() {
        let file = format!("images/{}.png", "a".repeat(64));
        let image = |sequence, at| serde_json::json!({"id":{"monitor":0,"epoch":1,"sequence":sequence},
            "capture_source":"ordinary","approval_generation":1,"recv_t_us":at,"source_t_us":at});
        let mut row = serde_json::json!({"seq":1,"recv_t_us":30,"kind":"still","admission_epoch":1,
            "file":file,"frame":image(1,10),"seen_frame":image(2,20),"seen_outcome":{"kind":"saved"}});
        let mut flags = 0;
        correct_still_row(&mut row, &mut |_, _, bounds| Ok(bounds.earliest.0 == 20), &mut |_| Ok(false),
            &mut |_, allowed| { flags |= image_flag(allowed); Ok(()) }).unwrap();
        assert_eq!(row["kind"], "still_dropped"); assert!(row["file"].is_null());
        assert_eq!(row["seen_file"], file); assert_eq!(row["seen_outcome"]["kind"], "saved");
        assert_eq!(row["seq"], 1); assert_eq!(row["recv_t_us"], 30); assert_eq!(flags, 3);
    }
    #[test]
    fn shared_still_keeps_before_until_its_own_withdrawal() {
        use std::collections::BTreeSet;
        let file = format!("images/{}.png", "a".repeat(64));
        let targets = BTreeSet::from([format!("raw/{file}")]);
        let frame = |n| serde_json::json!({"id":{"monitor":0,"epoch":1,"sequence":n},
            "capture_source":"ordinary","approval_generation":1,"recv_t_us":n,"source_t_us":n});
        let mut row = serde_json::json!({"kind":"still","admission_epoch":1,
            "file":file,"frame":frame(1),"seen_frame":frame(2),"seen_outcome":{"kind":"saved"}});
        assert!(withdraw_still_images(&mut row, &targets, &mut |id| Ok(id.sequence.0 == 2)).unwrap());
        assert_eq!(row["kind"], "still");
        assert_eq!(row["file"], file);
        assert_eq!(row["frame"], frame(1));
        assert!(row["seen_frame"].is_null());
        assert_eq!(row["seen_outcome"]["reason"], "approval_revoked");

        assert!(!withdraw_still_images(&mut row, &targets, &mut |id| Ok(id.sequence.0 == 2)).unwrap());

        assert!(withdraw_still_images(&mut row, &targets, &mut |_| Ok(true)).unwrap());
        assert_eq!(row["kind"], "still_dropped");
        assert!(row["file"].is_null());
    }
    #[test]
    fn current_stills_correction_preserves_an_out_of_batch_withdrawn_half() {
        let before = format!("images/{}.png", "a".repeat(64));
        let seen = format!("images/{}.png", "b".repeat(64));
        let frame = |n| serde_json::json!({"id":{"monitor":0,"epoch":1,"sequence":n},
            "capture_source":"ordinary","approval_generation":1,"recv_t_us":n,"source_t_us":n});
        let mut row = serde_json::json!({"kind":"still","admission_epoch":1,
            "file":before,"frame":frame(1),"seen_file":seen,"seen_frame":frame(2),"seen_outcome":{"kind":"saved"}});
        let targets = std::collections::BTreeSet::from([format!("raw/{before}")]);
        assert!(withdraw_still_images(&mut row, &targets, &mut |id| { assert_eq!(id.sequence.0, 1); Ok(true) }).unwrap());
        assert!(row["file"].is_null());
        assert_eq!(row["seen_file"], seen);
        assert_eq!(row["seen_frame"], frame(2));
        assert_eq!(row["seen_outcome"]["kind"], "saved");
        let targets = std::collections::BTreeSet::from([format!("raw/{seen}")]);
        assert!(withdraw_still_images(&mut row, &targets, &mut |id| { assert_eq!(id.sequence.0, 2); Ok(true) }).unwrap());
        assert!(row["seen_file"].is_null());
        assert_eq!(row["seen_outcome"]["reason"], "approval_revoked");
    }
    #[test]
    fn current_stills_rewrite_keeps_a_shared_seen_file_and_the_following_append() {
        for source in ["ordinary", "elevated"] {
            check_shared_still_rewrite(false, source);
            check_shared_still_rewrite(true, source);
        }
    }

    fn check_shared_still_rewrite(pressure: bool, source: &str) {
        use crate::package::journal::{JournalGroup, JournalOwner, JOURNAL_CAPACITY};
        let directory = Directory::new();
        fs::create_dir(directory.0.join("raw")).unwrap();
        let path = path(&directory.0, ArtifactKind::Journal(StreamId::Stills));
        let mut group = JournalGroup::default();
        let (mut ingress, owner) = if pressure {
            group.add(StreamId::Stills, path.clone(), |e| panic!("{e}"))
        } else {
            JournalOwner::spawn(StreamId::Stills, path.clone(), |_| {}).unwrap()
        };
        let file = format!("images/{}.png", "a".repeat(64));
        let frame = |n| serde_json::json!({"id":{"monitor":0,"epoch":1,"sequence":n},
            "capture_source":source,"approval_generation":1,"recv_t_us":n,"source_t_us":n});
        let row = serde_json::json!({"kind":"still","admission_epoch":1,
            "file":file,"frame":frame(1),"seen_frame":frame(2),"seen_outcome":{"kind":"saved"}});
        ingress.try_submit(SessionTimeUs(30), row).unwrap();
        if pressure {
            // Commit the shared row before filling the queue with later samples.
            let _ = group.service();
            for n in 1..JOURNAL_CAPACITY {
                let filler = serde_json::json!({"kind":"still_dropped","sample":n});
                ingress.try_submit(SessionTimeUs(31), filler).unwrap();
            }
        }
        let target = format!("raw/{file}");
        let targets = std::collections::BTreeSet::from([target.clone()]);
        let root = directory.0.clone();
        ingress.correct_stills(move |writer| correct_current_stills(writer, &root,
            &targets, &mut |id| Ok(id.sequence.0 == 1), &|| Ok(()))).unwrap();
        ingress.try_submit(SessionTimeUs(40), serde_json::json!({"kind":"still_dropped"})).unwrap();
        drop(ingress);
        if pressure { group.finish(); }
        let summary = owner.finish().unwrap();
        // CorrectStills occupies one FIFO position. The following append
        // displaces sample 1 silently and receives the next written sequence.
        let total = if pressure { JOURNAL_CAPACITY as u64 } else { 2 };
        assert_eq!(summary.rows, total);
        assert_eq!(summary.offered, total + u64::from(pressure));
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.gap_rows, 0);
        assert_eq!(summary.outcome_total(), Some(total));
        let mut rows = Rows::open(&path).unwrap();
        let first = rows.next(&|| Ok(())).unwrap().unwrap();
        println!("PERF_PAUSE published_use source={source} pressure={pressure} removed={} retained={}",
            first["file"].is_null(), first["seen_file"] == file);
        assert!(first["file"].is_null());
        assert_eq!(first["seen_file"], file);
        assert_eq!(first["recv_t_us"], 30);
        if pressure {
            for n in 2..JOURNAL_CAPACITY {
                let retained = rows.next(&|| Ok(())).unwrap().unwrap();
                assert_eq!(retained["sample"], n);
                assert_eq!(retained["seq"], n);
            }
        }
        let last = rows.next(&|| Ok(())).unwrap().unwrap();
        assert_eq!(last["seq"], total);
        assert_eq!(last["recv_t_us"], 40);
        assert!(rows.next(&|| Ok(())).unwrap().is_none());
    }
    #[test]
    fn current_segment_scan_is_bounded_and_uses_monitor_and_visible_prefix() {
        let dir = Directory::new();
        fs::create_dir(dir.0.join("raw")).unwrap();
        let mut original = segment();
        original.encoding = Some(serde_json::from_value(serde_json::json!({
            "admission_epoch":1,"first_frame":{"monitor":0,"epoch":1,"sequence":1},"first_geometry":1,
            "fps":30,"software":true,"configured_peak_bitrate":100000,"configured_mean_bitrate":100000,
            "capacity":{"segment_pictures":1,"staged_slots":2}
        })).unwrap());
        let mut other = frame(0, 100, 1); other.monitor = MonitorId(1);
        let mut wanted = frame(0, 100, 1); wanted.seq = 2;
        let mut bytes = serde_json::to_vec(&other).unwrap(); bytes.push(b'\n');
        bytes.extend(serde_json::to_vec(&wanted).unwrap()); bytes.push(b'\n');
        let prefix = crate::package::journal::ReadablePrefix { rows: 2, bytes: bytes.len() as u64 };
        // A later duplicate does not belong to the flushed lookup prefix.
        wanted.seq = 3;
        bytes.extend(serde_json::to_vec(&wanted).unwrap()); bytes.push(b'\n');
        fs::write(path(&dir.0, ArtifactKind::Journal(StreamId::Frames)), &bytes).unwrap();
        let frames = segment_frames(&dir.0, prefix, &original, &|| Ok(())).unwrap();
        assert_eq!(frames.len(), 1); assert_eq!(frames[0].seq, 2);
        assert!(segment_frames(&dir.0, crate::package::journal::ReadablePrefix { rows: 3, bytes: bytes.len() as u64 },
            &original, &|| Ok(())).is_err());
        original.frame_count = 2;
        assert!(segment_frames(&dir.0, prefix, &original, &|| Ok(())).is_err());
    }
    #[test]
    fn current_segment_scan_keeps_service_rows_out_of_picture_projection() {
        let dir = Directory::new(); fs::create_dir(dir.0.join("raw")).unwrap();
        let mut original = segment(); original.frame_count = 2;
        original.encoding = Some(serde_json::from_value(serde_json::json!({
            "admission_epoch":1,"first_frame":{"monitor":0,"epoch":1,"sequence":1},"first_geometry":1,
            "fps":30,"software":true,"configured_peak_bitrate":100000,"configured_mean_bitrate":100000,
            "capacity":{"segment_pictures":2,"staged_slots":4}
        })).unwrap());
        let first = serde_json::to_value(frame(0, 100, 1)).unwrap();
        let mut second = frame(100, 200, 1); second.seq = 5; second.frame_in_segment = Some(1);
        let services = [serde_json::json!({"seq":2,"kind":"gap","recv_t_us":2}),
            serde_json::json!({"seq":3,"kind":"health","recv_t_us":3}),
            serde_json::json!({"seq":4,"kind":"recorder_control","command":"stop_boundary","recv_t_us":4})];
        let mut rows = vec![first]; rows.extend(services.clone()); rows.push(serde_json::to_value(second).unwrap());
        let write = |rows: &[serde_json::Value]| {
            let bytes = rows.iter().map(|row| format!("{row}\n")).collect::<String>();
            fs::write(path(&dir.0, ArtifactKind::Journal(StreamId::Frames)), &bytes).unwrap();
            crate::package::journal::ReadablePrefix { rows: rows.len() as u64, bytes: bytes.len() as u64 }
        };
        let prefix = write(&rows);
        let frames = segment_frames(&dir.0, prefix, &original, &|| Ok(())).unwrap();
        assert_eq!(frames.iter().map(|frame| frame.seq).collect::<Vec<_>>(), vec![1, 5]);
        let repair = SegmentRepair { segments: Some(Vec::new()), mapping: vec![(1, None), (5, None)] };
        assert!(count_frame(&serde_json::json!({"seq":7}), &mut []).is_err());
        for original in services {
            count_frame(&original, &mut []).unwrap();
            let mut row = original.clone(); repair.rewrite_row(&mut row).unwrap(); assert_eq!(row, original);
        }
        rows[4].as_object_mut().unwrap().remove("admission_epoch");
        assert!(segment_frames(&dir.0, write(&rows), &original, &|| Ok(())).is_err());
        assert!(frame_for_segment(serde_json::json!({"seq":1,"encoded":"bad","monitor":0,"segment":1}), MonitorId(0), SegmentId(1)).is_err());
        assert!(frame_for_segment(serde_json::json!({"seq":1,"encoded":true,"monitor":0}), MonitorId(0), SegmentId(1)).is_err());
    }
    #[test]
    fn current_segment_mapping_preserves_unrelated_tail_and_row_identity() {
        let fragment = MediaFragment { segment: SegmentId(7), frame_in_segment: 0, pts_100ns: 50, duration_100ns: 20 };
        let mut mapping = Vec::new();
        assert!(record_mapping(&mut mapping, 2, 0, None).is_err());
        record_mapping(&mut mapping, 2, 2, None).unwrap();
        record_mapping(&mut mapping, 2, 4, None).unwrap();
        record_mapping(&mut mapping, 2, 2, Some(fragment)).unwrap();
        let other = MediaFragment { segment: SegmentId(8), frame_in_segment: 0, pts_100ns: 50, duration_100ns: 20 };
        assert!(record_mapping(&mut mapping, 2, 2, Some(other)).is_err());
        assert!(record_mapping(&mut mapping, 2, 6, None).is_err());
        let repair = SegmentRepair { segments: Some(Vec::new()), mapping };
        let mut row = serde_json::json!({"seq":2,"recv_t_us":90,"encoded":true,"segment":1,"frame_in_segment":2});
        repair.rewrite_row(&mut row).unwrap();
        assert_eq!(row["seq"], 2); assert_eq!(row["recv_t_us"], 90); assert_eq!(row["segment"], 7);
        let mut tail = serde_json::json!({"seq":6,"recv_t_us":91,"encoded":true,"segment":9});
        let unchanged = tail.clone(); repair.rewrite_row(&mut tail).unwrap(); assert_eq!(tail, unchanged);
        let mut revoked = serde_json::json!({"seq":4,"recv_t_us":90,"encoded":true,"frame_id":{},"segment":1});
        repair.rewrite_row(&mut revoked).unwrap();
        assert_eq!(revoked["seq"], 4); assert_eq!(revoked["recv_t_us"], 90);
        assert_eq!(revoked["encoded"], false); assert!(revoked.get("segment").is_none());
    }
    #[test]
    fn observer_minimum_uses_fixed_stop_and_full_qpc_second() {
        use crate::protocol::{QpcFrequency, QpcTick};
        let frequency = QpcFrequency(std::num::NonZeroU64::new(3_579_545).unwrap());
        let stop = QpcTick(10_000_000);
        assert!(!observer_minimum_elapsed(stop, stop, frequency).unwrap());
        for (now, expected) in [(13_579_544, false), (13_579_545, true)] {
            let elapsed = observer_minimum_elapsed(stop, QpcTick(now), frequency).unwrap();
            println!("PERF_STOP observer stop={} now={now} frequency={} elapsed={elapsed}", stop.0, frequency.0.get());
            assert_eq!(elapsed, expected);
        }
        assert!(observer_minimum_elapsed(stop, QpcTick(99_000_000), frequency).unwrap());
        assert!(observer_minimum_elapsed(stop, QpcTick(9_999_999), frequency).is_err());
        assert!(observer_minimum_elapsed(QpcTick(i64::MIN), QpcTick(i64::MAX), frequency).unwrap());
    }
    #[test]
    fn late_elevated_cut_separates_display_capture_and_both_png_references() {
        use crate::package::revocation::{domains::Domains, journal::Owner, Observation, ObservationKind,
            timeline::{Evidence, Scope, Eligibility}};
        let dir = Directory::new();
        let source = SelectedSourceKind::Elevated;
        let domain = Domain { epoch: 1, source, span: Span::new(SessionTimeUs(0), SessionTimeUs(100000)).unwrap() };
        let owner = Owner::<Observation>::start(dir.0.join("events.jsonl"), |_| {}).unwrap();
        for (at, received, eligibility) in [(0, 100, Eligibility::Allowed), (20000, 21000, Eligibility::Allowed),
            (10000, 90000, Eligibility::Unknown)] {
            let at = SessionTimeUs(at);
            assert!(owner.recorder().append(Observation { evidence: Evidence { revision: 0,
                scope: Scope::Admission(1), bounds: Bounds { earliest: at, latest: at },
                received: SessionTimeUs(received), eligibility, settled_by: None },
                approval_generation: None, observation: ObservationKind::Boundary }));
        }
        let order = owner.seal().unwrap().sources(&dir.0.join("sources")).unwrap();
        let mut history = History::closed(Domains::Closed(vec![domain]), &order, &dir.0.join("index"), &|| Ok(())).unwrap();
        assert!(history.domain(1, SelectedSourceKind::Ordinary).is_err());
        let segment = segment();
        for (start, end, captured, keep) in [(50000, 80000, 6000, true), (120000, 150000, 6000, false),
            (250000, 280000, 6000, true), (250000, 280000, 10000, false)] {
            let mut picture = frame(start, end, captured);
            picture.capture_source = Some(source);
            picture.capture_recv_t_us = Some(SessionTimeUs(30000));
            assert_eq!(retained(&picture, &segment, (start, end), &mut history, &|| Ok(())).unwrap().is_some(), keep);
        }
        let file = format!("images/{}.png", "a".repeat(64));
        let image = |sequence, at| serde_json::json!({"id":{"monitor":0,"epoch":1,"sequence":sequence},
            "capture_source":source,"approval_generation":1,"recv_t_us":30000,"source_t_us":at});
        for (before, seen, before_allowed) in [(10000, 20000, false), (9999, 19999, true)] {
            let mut row = serde_json::json!({"seq":1,"recv_t_us":40000,"kind":"still","admission_epoch":1,
                "file":file,"frame":image(1,before),"seen_frame":image(2,seen),"seen_outcome":{"kind":"saved"}});
            let mut flags = 0;
            correct_still_row(&mut row, &mut |epoch, kind, bounds| history.permits_capture(epoch, kind, bounds, &|| Ok(())),
                &mut |_| Ok(false), &mut |_, allowed| { flags |= image_flag(allowed); Ok(()) }).unwrap();
            assert_eq!(flags, 3);
            assert_eq!(row["frame"].is_object(), before_allowed);
            assert_eq!(row["seen_frame"].is_object(), !before_allowed);
            assert_eq!(row["recv_t_us"], 40000);
        }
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
    fn closed_segment_lookahead_keeps_lane_order_and_stops_at_its_last_picture() {
        let dir = Directory::new();
        let input = dir.0.join("frames.jsonl");
        let mut rows = Vec::new();
        for position in 0..600 {
            for monitor in 0..4 {
                let mut row = frame(0, 100, 1);
                row.monitor = MonitorId(monitor);
                row.seq = rows.len() as u64 + 1;
                row.frame_in_segment = Some(position);
                rows.push(serde_json::to_string(&row).unwrap());
            }
        }
        fs::write(&input, format!("{}\n", rows.join("\n"))).unwrap();
        let mut segment = segment();
        segment.frame_count = 600;
        segment.encoding = Some(serde_json::from_value(serde_json::json!({
            "admission_epoch":1,"first_frame":{"monitor":0,"epoch":1,"sequence":1},"first_geometry":1,
            "fps":30,"software":true,"configured_peak_bitrate":100000,"configured_mean_bitrate":100000,
            "capacity":{"segment_pictures":600,"staged_slots":1200}
        })).unwrap());
        let read = |monitor, segment: &SegmentSummary, check: &dyn Fn() -> io::Result<()>| {
            let mut reader = Rows::open(&input)?;
            for _ in 0..monitor { reader.next(&|| Ok(()))?; }
            let first = serde_json::from_value(reader.next(&|| Ok(()))?.ok_or_else(invalid)?)
                .map_err(io::Error::other)?;
            read_segment_frames(first, reader, segment, check)
        };
        for monitor in 0..4 {
            segment.monitor = MonitorId(monitor);
            let frames = read(monitor, &segment, &|| Ok(())).unwrap();
            assert_eq!(frames.len(), 600);
            assert!(frames.iter().enumerate().all(|(i, f)| f.seq == 4*i as u64 + u64::from(monitor) + 1));
        }
        assert!(read(3, &segment, &|| Err(io::Error::other("cancelled"))).is_err());
        segment.frame_count += 1;
        assert!(read(3, &segment, &|| Ok(())).is_err());
    }
    #[test]
    fn closed_segment_is_rechecked_against_changed_final_evidence() {
        let earlier = Directory::new();
        let closed = Directory::new();
        let input = Directory::new();
        let mut earlier_history = history_with_exclusion(&earlier.0, false);
        let mut sealed_history = history(&closed.0);
        fs::create_dir_all(input.0.join("raw")).unwrap();
        let original = frame(250000,280000,15000);
        let mut bytes = serde_json::to_vec(&original).unwrap(); bytes.push(b'\n');
        fs::write(path(&input.0,ArtifactKind::Journal(StreamId::Frames)),bytes).unwrap();
        let mut segment = segment();
        segment.encoding = Some(serde_json::from_value(serde_json::json!({
            "admission_epoch":1,"first_frame":{"monitor":0,"epoch":1,"sequence":1},"first_geometry":1,
            "fps":30,"software":true,"configured_peak_bitrate":100000,"configured_mean_bitrate":100000,
            "capacity":{"segment_pictures":1,"staged_slots":2}
        })).unwrap());
        let mut rows = Rows::open(&path(&input.0, ArtifactKind::Journal(StreamId::Frames))).unwrap();
        let first = serde_json::from_value(rows.next(&|| Ok(())).unwrap().unwrap()).unwrap();
        let frames = read_segment_frames(first, rows, &segment, &|| Ok(())).unwrap();
        let bounds = (250000,280000);
        assert_eq!(retained(&frames[0],&segment,bounds,&mut earlier_history,&|| Ok(())).unwrap(),Some(bounds));
        assert_eq!(retained(&frames[0],&segment,bounds,&mut sealed_history,&|| Ok(())).unwrap(),None);
        assert_eq!(retained(&original,&segment,bounds,&mut sealed_history,&|| Ok(())).unwrap(),None);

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
        let mut decisions = ImageDecisions::new(&[]);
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
        assert!(install(&root, &staged, &[], &|| Err(io::Error::other("shutdown"))).is_err());
        assert!(root.join(&revoked).exists(), "cancel before installation preserves original");
        install(&root, &staged, &[], &|| Ok(())).unwrap();
        assert!(root.join(shared).exists());
        assert!(!root.join(&revoked).exists());
        assert!(!root.join(revoked).with_extension("png.pending").exists());
    }
    #[test]
    fn png_digest_overflow_keeps_the_resident_chunk_bounded() {
        let mut decisions = ImageDecisions::new(&[]);
        for i in 0..ImageDecisions::RESIDENT_LIMIT {
            decisions.record(&format!("raw/images/{i:064x}.png"), false).unwrap();
        }
        assert!(!decisions.overflow);
        decisions.record(&format!("raw/images/{:064x}.png", ImageDecisions::RESIDENT_LIMIT), false).unwrap();
        assert!(decisions.overflow);
        assert_eq!(decisions.resident.len(), ImageDecisions::RESIDENT_LIMIT);
    }

    #[test]
    fn overflow_cleanup_uses_both_row_versions_and_keeps_shared_bytes() {
        let dir = Directory::new();
        let (domains, source) = image_fixture_sources(&dir.0, false);
        let work = dir.0.join("work");
        let history = History::closed(domains, &source, &work, &|| Ok(())).unwrap();
        fs::create_dir_all(dir.0.join("raw/images")).unwrap();
        let shared = format!("images/{:064x}.png", 1);
        let denied = format!("images/{:064x}.png", 2);
        let old = dir.0.join("old-stills");
        let journal = path(&dir.0, ArtifactKind::Journal(StreamId::Stills));
        let row = serde_json::json!({"seq":1,"kind":"still","file":shared,"seen_file":denied});
        let retained = serde_json::json!({"seq":2,"kind":"still","file":shared});
        fs::write(&old, format!("{row}\n{retained}\n")).unwrap();
        let dropped = serde_json::json!({"seq":1,"kind":"still_dropped"});
        fs::write(&journal, format!("{dropped}\n{retained}\n")).unwrap();
        let shared = dir.0.join("raw").join(shared);
        let pending = dir.0.join("raw").join(denied).with_extension("png.pending");
        fs::write(&shared, b"shared").unwrap();
        fs::write(&pending, b"pending").unwrap();
        cleanup_remaining_png(&dir.0, &work, &ImageDecisions::new(&[]), &mut Rows::open(&old).unwrap(),
            &history, &source, &|_| Ok(false), &|| Ok(())).unwrap();
        let kept = shared.exists();
        let leftover = pending.exists();
        println!("PERF_STOP png shared={kept} pending={leftover}");
        assert!(kept);
        assert!(!leftover);
    }

    #[test]
    fn closed_image_inventory_keeps_only_files_named_by_either_reference_column() {
        let dir = Directory::new();
        fs::create_dir(dir.0.join("raw")).unwrap();
        let images = (0..3).map(|i| crate::package::metadata::ImageFile {
            file: format!("raw/images/{:064x}.png", i), bytes: 1, width: 1, height: 1,
        }).collect::<Vec<_>>();
        let mut decisions = ImageDecisions::new(&images);
        decisions.record(&images[0].file, true).unwrap();
        decisions.record_row(&serde_json::json!({"seq":1,"file":&images[0].file[4..],"seen_file":&images[1].file[4..]}),
            [(images[0].file.clone(), image_flag(true) | image_flag(false))].into()).unwrap();
        assert_eq!(decisions.flags(&images[0].file).unwrap(), 7);
        let outside = format!("images/{:064x}.png", 3);
        decisions.record_row(&serde_json::json!({"seen_file":outside}), Default::default()).unwrap();
        assert!(decisions.record_row(&serde_json::json!({"file":"images/../bad.png"}), Default::default()).is_err());
        assert!(decisions.resident.is_empty());
        decisions.record(&images[2].file, true).unwrap(); // Provenance alone does not publish a reference.
        let kept = decisions.inventory(images.iter().map(Cow::Borrowed), &|| Ok(())).unwrap();
        assert_eq!(kept.as_slice(), &images[..2]);
        let subset = [images[0].clone(), images[2].clone()];
        let kept = decisions.inventory(subset.clone().into_iter().map(Cow::Owned), &|| Ok(())).unwrap();
        assert_eq!(kept.as_slice(), &subset[..1]);
    }
}

