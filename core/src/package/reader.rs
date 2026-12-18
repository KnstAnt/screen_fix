//! Streaming inspection of closed v6/v7 evidence. Inspection never modifies an attempt.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;

use crate::protocol::{
    AdmissionEpoch, EventRef, FrameId, GeometryEpoch, GeometryId, MonitorId, SegmentId, SessionTimeUs, StreamId,
};

use super::{
    ArtifactKind, ArtifactRef,
    error::{PackageError, PackageOperation, PackageResult},
    journal::{MAX_ROW_BYTES, StreamSummary},
    manifest::{
        AttemptManifest, CaptureDisposition, HealthSummary, ImageFile, LostActivity, MANIFEST_VERSION,
        MissingVideoSlot, PackageState, SegmentSummary, SelectedSourceKind, SourceEvidence,
    },
    outcome::{GapRecord, HealthKind},
    owner::AttemptLayout,
    row::{RowCounts, RowKind},
};

/// Context is read first: its pause and discontinuity rows bound the gate 3
/// and gate 4 checks of the later journals (M1-10).
pub(super) const STREAMS: [StreamId; 4] = [StreamId::Context, StreamId::Input, StreamId::Frames, StreamId::Stills];

#[derive(Deserialize)]
struct Envelope {
    seq: u64,
    recv_t_us: SessionTimeUs,
    /// Absent only on frames rows.
    kind: Option<String>,
}

#[derive(Deserialize)]
struct FrameRow {
    monitor: MonitorId,
    slot: u64,
    encoded: bool,
    admission_epoch: AdmissionEpoch,
    segment: Option<SegmentId>,
    frame_in_segment: Option<u64>,
    media_fragments: Option<Vec<super::manifest::MediaFragment>>,
    pts_100ns: Option<i64>,
    duration_100ns: Option<i64>,
    frame_id: Option<FrameId>,
    /// Optional for older v6 recordings; new video rows retain capture provenance.
    approval_generation: Option<u64>,
    capture_source: Option<SelectedSourceKind>,
    source_t_us: Option<SessionTimeUs>,
    capture_recv_t_us: Option<SessionTimeUs>,
    source_uncertainty_us: Option<crate::protocol::UncertaintyUs>,
    geometry_version: Option<GeometryEpoch>,
    geometry: Option<crate::capture::frame::MonitorGeometry>,
    reason: Option<MissingVideoSlot>,
}

impl FrameRow {
    fn valid_capture_provenance(&self) -> bool {
        if self.approval_generation == Some(0) { return false; }
        if self.capture_source == Some(SelectedSourceKind::Elevated) && self.approval_generation.is_none() { return false; }
        // Both additions are optional for older v6 rows. When supplied, they
        // must describe an actual capture, never a row without source identity.
        if self.approval_generation.is_some() || self.source_uncertainty_us.is_some() || self.capture_source.is_some() {
            self.frame_id.is_some() && self.source_t_us.is_some() && self.capture_recv_t_us.is_some()
        } else { true }
    }
}

/// A monitor's slot range that a resume row names as paused.
#[derive(Deserialize)]
struct PausedSlots {
    monitor: MonitorId,
    first_paused_slot: u64,
    end_slot_exclusive: Option<u64>,
}

/// The frames rows of one monitor seen so far.
#[derive(Default)]
struct MonitorSlots {
    /// The next slot: contiguous except across a paused range.
    next: u64,
    rows: u64,
    encoded: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct SourceSummary {
    pub standard_intervals: usize,
    pub enhanced_intervals: usize,
    pub standard_coverage_us: u64,
    pub enhanced_coverage_us: u64,
    pub blind_intervals: usize,
    pub uncertified_tails: usize,
    pub failure: Option<super::source::SourceFailure>,
    pub cleanup_failure: Option<super::source::SourceFailure>,
    pub truncated: bool,
}

impl SourceSummary {
    pub fn mode_label(&self) -> Option<&'static str> {
        match (self.standard_intervals != 0, self.enhanced_intervals != 0) {
            (true, true) => Some("standard and enhanced capture"),
            (true, false) => Some("standard capture"),
            (false, true) => Some("enhanced capture"),
            (false, false) => None,
        }
    }
}

impl SourceEvidence {
    pub fn summary(&self) -> SourceSummary {
        let mut summary = SourceSummary {
            standard_intervals: 0, enhanced_intervals: 0, standard_coverage_us: 0, enhanced_coverage_us: 0,
            blind_intervals: self.blind.len(), uncertified_tails: self.uncertified_tails.len(),
            failure: self.failure, cleanup_failure: self.cleanup_failure, truncated: self.truncated,
        };
        for interval in &self.intervals {
            let duration = u64::try_from(interval.before_t_us.0.saturating_sub(interval.start_t_us.0)).unwrap_or(0);
            match interval.source {
                SelectedSourceKind::Ordinary => {
                    summary.standard_intervals += 1;
                    summary.standard_coverage_us = summary.standard_coverage_us.saturating_add(duration);
                }
                SelectedSourceKind::Elevated => {
                    summary.enhanced_intervals += 1;
                    summary.enhanced_coverage_us = summary.enhanced_coverage_us.saturating_add(duration);
                }
            }
        }
        summary
    }

    pub(super) fn validate(&self, stop: Option<SessionTimeUs>) -> PackageResult<()> {
        let valid_bound = |start: SessionTimeUs, before: SessionTimeUs| {
            start.0 >= 0 && start < before && stop.is_none_or(|end| before <= end)
        };
        let registrations: BTreeSet<_> = self.elevated.iter()
            .flat_map(|source| source.registrations.iter().map(|entry| entry.epoch.0)).collect();
        if self.intervals.iter().any(|interval| {
            interval.epoch.0 == 0 || !valid_bound(interval.start_t_us, interval.before_t_us)
                || (interval.source == SelectedSourceKind::Elevated) != interval.source_generation.is_some()
                || (interval.source == SelectedSourceKind::Elevated && !self.truncated
                    && !registrations.contains(&interval.epoch.0))
        }) || self.intervals.windows(2).any(|pair| {
            pair[0].epoch.0 > pair[1].epoch.0 || pair[0].before_t_us > pair[1].start_t_us
        }) || self.blind.iter().any(|interval| {
            interval.epoch.0 == 0 || !valid_bound(interval.start_t_us, interval.before_t_us)
        }) || self.uncertified_tails.iter().any(|entry| {
            entry.epoch.0 == 0 || entry.tail.first_t_us.0 < 0 || entry.tail.first_t_us > entry.tail.cutoff_t_us
                || stop.is_some_and(|end| entry.tail.cutoff_t_us > end)
        }) || self.elevated.as_ref().is_some_and(|elevated| {
            (elevated.authenticated && !elevated.requested)
                || ((elevated.configured || elevated.stopped || !elevated.registrations.is_empty()) && !elevated.authenticated)
                || elevated.registrations.iter().any(|entry| entry.epoch.0 == 0)
        }) {
            return Err(PackageError::InvalidManifest);
        }
        Ok(())
    }
}

/// Read-only view of a v6 attempt.
pub struct PackageReader {
    layout: AttemptLayout,
    media_stage: Option<(PathBuf, BTreeMap<MonitorId, SegmentId>, super::revocation::rows::JournalPaths)>,
    manifest: AttemptManifest,
}

impl PackageReader {
    pub fn open(root: &Path) -> PackageResult<Self> {
        let file = File::open(root.join("manifest.json"))
            .map_err(|e| PackageError::io(PackageOperation::OpenManifest, e))?;
        let mut input = BufReader::new(file);
        let decode_error = |error: serde_json::Error| PackageError::io(PackageOperation::ReadManifest, error.into());
        let manifest: AttemptManifest = match serde_json::from_reader(&mut input) {
            Ok(manifest) => manifest,
            Err(error) => {
                // Older or newer schemas may fail to decode before their version is known.
                #[derive(Deserialize)]
                struct Version { version: u16 }
                input.rewind().map_err(|e| PackageError::io(PackageOperation::ReadManifest, e))?;
                let version = serde_json::from_reader::<_, Version>(input).map_err(decode_error)?.version;
                if version != 6 && version != MANIFEST_VERSION {
                    return Err(PackageError::UnsupportedVersion(version));
                }
                return Err(decode_error(error));
            }
        };
        if manifest.version != 6 && manifest.version != MANIFEST_VERSION {
            return Err(PackageError::UnsupportedVersion(manifest.version));
        }
        if manifest.version == 6 && manifest.monitor_video.iter().any(|video| video.repaired_samples.is_some()) {
            return Err(PackageError::InvalidManifest);
        }
        if manifest.selected_displays.is_empty()
            || manifest.selected_displays.len() > crate::config::MAX_SELECTED_MONITORS
            || manifest.selected_displays.iter().enumerate().any(|(index, id)| manifest.selected_displays[..index].contains(id))
            || (manifest.state == PackageState::Complete) != (manifest.capture == CaptureDisposition::Recorded)
            || (manifest.capture == CaptureDisposition::Failed) != manifest.failed_step.is_some()
        {
            return Err(PackageError::InvalidManifest);
        }
        if manifest.health.as_ref().is_some_and(|health| {
            *health != HealthSummary::new(&manifest.streams, health.activity_losses.clone(), health.omitted_health,
                health.undelivered_frames.clone())
                || (manifest.state == PackageState::Complete
                    && (!health.undelivered_frames.is_empty()
                        || health.activity_losses.iter().any(|loss| loss.activity == LostActivity::Required)))
        }) {
            return Err(PackageError::InvalidManifest);
        }
        if let Some(source) = &manifest.source_evidence {
            source.validate(manifest.clock.as_ref().and_then(|clock| clock.stop.map(|stop| stop.time)))?;
        }
        if manifest.state == PackageState::Complete && manifest.profile.is_some() {
            manifest.validate_recorded_inventory()?;
        }
        let layout = AttemptLayout::new(manifest.attempt_id.clone(), root.to_owned());
        Ok(Self { layout, media_stage: None, manifest })
    }

    pub(crate) fn for_repair(root: &Path, mut manifest: AttemptManifest) -> Self {
        manifest.state = PackageState::Complete;
        Self { layout: AttemptLayout::new(manifest.attempt_id.clone(), root.to_owned()), media_stage: None, manifest }
    }

    /// Only these correction outputs are staged. All closed, unchanged assets
    /// retain their canonical owner and still pass the ordinary reader checks.
    pub(crate) fn with_media_stage(mut self, directory: &Path, journals: &super::revocation::rows::JournalPaths, canonical: &[super::manifest::MonitorVideo]) -> Self {
        let limits = canonical.iter().filter_map(|monitor| Some((monitor.monitor, monitor.last_segment_id()?))).collect();
        self.media_stage = Some((directory.to_owned(), limits, journals.clone()));
        self
    }

    pub fn manifest(&self) -> &AttemptManifest {
        &self.manifest
    }

    pub fn artifact_for_uri(&self, uri: &str) -> Option<ArtifactRef> {
        ArtifactRef::from_relative_uri(self.layout.id().clone(), uri)
    }

    pub fn open_artifact(&self, artifact: &ArtifactRef) -> PackageResult<BufReader<File>> {
        open_artifact(artifact.kind, self.artifact_path(artifact)?)
    }

    pub(super) fn artifact_path(&self, artifact: &ArtifactRef) -> PackageResult<PathBuf> {
        if artifact.attempt != *self.layout.id() {
            return Err(PackageError::WrongAttempt);
        }
        let listed = match artifact.kind {
            ArtifactKind::Journal(stream) if self.manifest.state == PackageState::Complete => {
                self.manifest.streams.contains_key(&stream)
            }
            ArtifactKind::StillImage(_) | ArtifactKind::CursorImage(_) => self.image_entry(artifact).is_some(),
            ArtifactKind::VideoSegment { monitor, segment } => self.manifest.monitor_video.iter()
                .any(|video| video.monitor == monitor && video.segments.iter().any(|entry| entry.segment == segment)),
            _ => true,
        };
        if !listed {
            return Err(PackageError::ArtifactNotInventoried(artifact.kind));
        }
        Ok(self.listed_path(artifact.kind))
    }

    /// Resolve a descriptor already found in this attempt's inventory.
    fn listed_path(&self, kind: ArtifactKind) -> PathBuf {
        if let Some((stage, canonical, journals)) = &self.media_stage {
            let staged = match kind {
                ArtifactKind::Journal(StreamId::Frames) => return journals.frames.clone(),
                ArtifactKind::Journal(StreamId::Stills) => return journals.stills.clone(),
                ArtifactKind::VideoSegment { monitor, segment } => canonical.get(&monitor).is_none_or(|last| segment > *last),
                _ => false,
            };
            if staged { return stage.join(kind.relative_uri()); }
        }
        self.layout.path(kind)
    }

    /// The output inventory entry of a still or cursor image: `None` when the
    /// image is not listed, `Some(None)` when its owner reported no inventory.
    fn image_entry(&self, artifact: &ArtifactRef) -> Option<Option<&ImageFile>> {
        let files = match artifact.kind {
            ArtifactKind::StillImage(_) => &self.manifest.images,
            ArtifactKind::CursorImage(_) => &self.manifest.cursors,
            _ => return None,
        };
        let Some(files) = files else { return Some(None) };
        let uri = artifact.relative_uri();
        files.binary_search_by(|entry| entry.file.as_str().cmp(uri.as_str())).ok().map(|index| Some(&files[index]))
    }

    /// The source timeline is optional.
    pub fn source_summary(&self) -> Option<SourceSummary> {
        self.manifest.source_evidence.as_ref().map(SourceEvidence::summary)
    }

    /// Inspect listed JSONL journals and media references with one bounded line at a time.
    /// The closed-package verifier compares decoded MP4 timing after these row-level gates.
    /// Incomplete attempts can lack summaries for journals that failed to close.
    /// Gates 1–4 of M1-10 are checked in the same single pass over each journal;
    /// the first failing rule is returned with its gate, stream and row.
    pub fn validate_gates(&self) -> PackageResult<()> {
        self.validate_gates_checked(&|| Ok(()))
    }

    pub(crate) fn validate_gates_checked(&self, check: &dyn Fn() -> io::Result<()>) -> PackageResult<()> {
        let mut scan = JournalScan::new(self, check)?;
        for stream in STREAMS {
            let Some(summary) = self.manifest.streams.get(&stream) else {
                if scan.strict { return Err(PackageError::InvalidManifest); }
                continue;
            };
            scan.journal(stream, summary)?;
        }
        scan.finish()
    }

    /// Final Stop only: prove references from the complete frames journal
    /// before the file owner can remove any unreferenced video. Failed attempts
    /// may have slot gaps; malformed/truncated journals are never an empty set.
    pub(crate) fn retain_referenced_video(&self, video: &mut [super::manifest::MonitorVideo],
        check: &dyn Fn() -> io::Result<()>) -> PackageResult<()> {
        if self.manifest.monitor_video.iter().enumerate().any(|(index, monitor)|
            self.manifest.monitor_video[..index].iter().any(|prior| prior.monitor == monitor.monitor)
                || monitor.segments.iter().any(|segment| segment.monitor != monitor.monitor)) {
            return Err(PackageError::InvalidManifest);
        }
        let summary = self.manifest.streams.get(&StreamId::Frames).ok_or(PackageError::InvalidManifest)?;
        let mut scan = JournalScan::prepare(self, check, false)?;
        scan.strict = false;
        scan.journal(StreamId::Frames, summary)?;
        // Reuse the parser's actual scalar/fragment progress. A missing
        // descriptor already failed in check_frame_row; now require complete
        // physical descriptions. The shared final inventory checks every
        // retained file extent before its first removal.
        for progress in scan.segments.values() {
            if progress.frames == 0 { continue; }
            check().map_err(|error| PackageError::io(PackageOperation::ReadArtifact, error))?;
            if progress.frames != progress.summary.frame_count || progress.end_100ns != progress.summary.local_end_100ns {
                return Err(PackageError::InvalidJournal { stream: StreamId::Frames, row: 0 });
            }
            if progress.summary.published_bytes.is_none_or(|bytes| bytes == 0) {
                return Err(PackageError::InvalidArtifact(ArtifactKind::VideoSegment {
                    monitor: progress.summary.monitor, segment: progress.summary.segment }));
            }
        }
        check().map_err(|error| PackageError::io(PackageOperation::ReadArtifact, error))?;
        for monitor in video {
            monitor.segments.retain(|segment| scan.segments.get(&(monitor.monitor, segment.segment))
                .is_some_and(|progress| progress.frames != 0));
        }
        Ok(())
    }

    /// Check one image a journal row names. A name that is not an inventoried
    /// image of the expected kind is an error of the naming row (`row_error`).
    fn validate_image(
        &self, artifact: Option<ArtifactRef>, still: bool, row_error: impl Fn() -> PackageError,
    ) -> PackageResult<[u32; 2]> {
        let artifact = artifact.ok_or_else(&row_error)?;
        if !matches!((artifact.kind, still), (ArtifactKind::StillImage(_), true) | (ArtifactKind::CursorImage(_), false)) {
            return Err(row_error());
        }
        if artifact.attempt != *self.layout.id() { return Err(PackageError::WrongAttempt); }
        let entry = self.image_entry(&artifact).ok_or(PackageError::ArtifactNotInventoried(artifact.kind))?;
        let invalid = || PackageError::InvalidArtifact(artifact.kind);
        let mut file = open_artifact(artifact.kind, self.listed_path(artifact.kind))?;
        let mut header = [0; 24];
        file.read_exact(&mut header).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof { invalid() }
            else { PackageError::io(PackageOperation::ReadArtifact, error) }
        })?;
        if &header[..16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR" {
            return Err(invalid());
        }
        let width = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
        let height = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
        if width == 0 || height == 0 { return Err(invalid()); }
        if let Some(entry) = entry {
            let bytes = file.get_ref().metadata()
                .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error))?.len();
            if (entry.width, entry.height, entry.bytes) != (width, height, bytes) {
                return Err(invalid());
            }
        }
        Ok([width, height])
    }
}

fn open_artifact(kind: ArtifactKind, path: PathBuf) -> PackageResult<BufReader<File>> {
    // Empty journals are legitimate. Media and the physical manifest must be nonempty.
    let meta = fs::symlink_metadata(&path).map_err(|e| PackageError::io(PackageOperation::InspectArtifact, e))?;
    if !meta.file_type().is_file() || (meta.len() == 0 && !matches!(kind, ArtifactKind::Journal(_))) {
        return Err(PackageError::InvalidArtifact(kind));
    }
    File::open(path).map(BufReader::new)
        .map_err(|e| PackageError::io(PackageOperation::OpenArtifact, e))
}

/// The frames rows seen so far of one inventoried segment.
struct SegmentProgress<'a> {
    summary: &'a SegmentSummary,
    frames: u64,
    last_pts: Option<i64>,
    /// The end of the last frame: its PTS plus its duration.
    end_100ns: i64,
}

/// The single pass over an attempt's journals (M1-10 gates 1–4).
struct JournalScan<'a> {
    check: &'a dyn Fn() -> io::Result<()>,
    reader: &'a PackageReader,
    /// A complete attempt with a profile: every inventory rule applies.
    strict: bool,
    segments: BTreeMap<(MonitorId, SegmentId), SegmentProgress<'a>>,
    monitor_slots: BTreeMap<MonitorId, MonitorSlots>,
    /// The paused slot ranges `[first, end)` of each monitor, from the
    /// context journal's resume rows, which are read before the frames.
    paused_slots: BTreeMap<MonitorId, BTreeMap<u64, u64>>,
    gates: Gates,
    // Closed artifacts, shared only within this journal scan. FIFO eviction
    // changes IO cost, never which row/type/dimension checks run.
    images: VecDeque<(ArtifactKind, [u32; 2])>,
    #[cfg(test)] image_reads: usize,
}

impl<'a> JournalScan<'a> {
    /// Every inventoried segment is a nonempty file of its listed size.
    fn new(reader: &'a PackageReader, check: &'a dyn Fn() -> io::Result<()>) -> PackageResult<Self> {
        Self::prepare(reader, check, true)
    }

    fn prepare(reader: &'a PackageReader, check: &'a dyn Fn() -> io::Result<()>, inspect_inventory: bool) -> PackageResult<Self> {
        let manifest = &reader.manifest;
        let mut segments = BTreeMap::new();
        for video in &manifest.monitor_video {
            for segment in &video.segments {
                check().map_err(|error| PackageError::io(PackageOperation::ReadArtifact, error))?;
                if inspect_inventory {
                    let kind = ArtifactKind::VideoSegment { monitor: video.monitor, segment: segment.segment };
                    let file = open_artifact(kind, reader.listed_path(kind))?;
                    let bytes = file.get_ref().metadata()
                        .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error))?.len();
                    if segment.published_bytes.is_some_and(|listed| listed != bytes) {
                        return Err(PackageError::InvalidArtifact(kind));
                    }
                }
                let progress = SegmentProgress { summary: segment, frames: 0, last_pts: None, end_100ns: 0 };
                if segments.insert((video.monitor, segment.segment), progress).is_some() {
                    return Err(PackageError::InvalidManifest);
                }
            }
        }
        Ok(Self {
            check, reader, strict: manifest.state == PackageState::Complete && manifest.profile.is_some(),
            segments, monitor_slots: BTreeMap::new(), paused_slots: BTreeMap::new(), gates: Gates::default(),
            images: VecDeque::new(),
            #[cfg(test)] image_reads: 0,
        })
    }

    /// Check one journal row by row and reconcile it with its summary.
    fn journal(&mut self, stream: StreamId, summary: &StreamSummary) -> PackageResult<()> {
        let manifest = &self.reader.manifest;
        let mut file = self.reader.open_artifact(&ArtifactRef {
            attempt: manifest.attempt_id.clone(), kind: ArtifactKind::Journal(stream),
        })?;
        let mut count = 0_u64;
        let mut receipt = None;
        let mut gap_rows = 0_u64;
        let mut dropped = 0_u64;
        let mut counts = RowCounts::default();
        let mut line = Vec::new();
        loop {
            (self.check)().map_err(|error| PackageError::io(PackageOperation::ReadArtifact, error))?;
            let error = || PackageError::InvalidJournal { stream, row: count.saturating_add(1) };
            line.clear();
            let bytes = (&mut file).take((MAX_ROW_BYTES + 32) as u64).read_until(b'\n', &mut line)
                .map_err(|e| PackageError::io(PackageOperation::ReadArtifact, e))?;
            if bytes == 0 { break; }
            if line.last() != Some(&b'\n') { return Err(error()); }
            let value: Value = serde_json::from_slice(&line).map_err(|_| error())?;
            if stream == StreamId::Input && id_only(&value) {
                let seq = count.checked_add(1).ok_or_else(error)?;
                if value["seq"].as_u64() != Some(seq) { return Err(error()); }
                self.gates.removed(seq);
                count = seq;
                continue;
            }
            let envelope = Envelope::deserialize(&value).map_err(|_| error())?;
            if envelope.seq != count.saturating_add(1) || receipt.is_some_and(|previous| envelope.recv_t_us < previous) {
                return Err(error());
            }
            let kind = envelope.kind.as_deref().map(RowKind::parse);
            if let Some(kind) = kind {
                counts.count_row(&kind.tally(&value));
            }
            if stream == StreamId::Frames && kind.is_some() {
                // A failed stream may contain the existing gap/health service
                // rows. Never interpret an unknown row or a service row with
                // frame mapping fields as evidence that media is unreferenced.
                if !matches!(kind, Some(RowKind::Gap | RowKind::Health))
                    || ["encoded", "segment", "frame_in_segment", "pts_100ns", "duration_100ns",
                        "media_fragments", "frame_id", "slot"].iter().any(|key| value.get(*key).is_some()) {
                    return Err(error());
                }
            }
            match (stream, kind) {
                // The frames stream has no gap or health rows.
                (StreamId::Frames, Some(_)) if self.strict => return Err(error()),
                (_, Some(RowKind::Gap)) => {
                    let gap = GapRecord::deserialize(&value).map_err(|_| error())?;
                    if !gap.is_valid(envelope.recv_t_us) {
                        return Err(error());
                    }
                    gap_rows += 1;
                    if let Some(count) = gap.count {
                        dropped = dropped.saturating_add(count);
                    }
                    counts.count_gap(&gap);
                }
                // A per-second `input_health` row carries counts, not a health condition.
                (_, Some(kind)) if kind == RowKind::health(stream) && value.get("health").is_some() => {
                    if HealthKind::deserialize(&value["health"]).is_err() {
                        return Err(error());
                    }
                    counts.count_health();
                }
                (StreamId::Frames, None) => self.check_frame_row(&value, error)?,
                (_, None) => return Err(error()),
                (StreamId::Stills, Some(kind @ (RowKind::Still | RowKind::StillDropped))) => {
                    self.check_still_row(kind, &value, envelope.seq, error)?;
                }
                (StreamId::Context, Some(RowKind::CursorAsset)) => self.check_cursor_asset(&value, error)?,
                (StreamId::Context, Some(RowKind::Resume)) => {
                    let ranges = Option::<Vec<PausedSlots>>::deserialize(&value["paused_slots"]).map_err(|_| error())?;
                    for range in ranges.into_iter().flatten() {
                        if let Some(end) = range.end_slot_exclusive {
                            self.paused_slots.entry(range.monitor).or_default().insert(range.first_paused_slot, end);
                        }
                    }
                }
                _ => {}
            }
            self.gates.row(stream, envelope.seq, envelope.recv_t_us, kind, &value)?;
            count = envelope.seq;
            receipt = Some(envelope.recv_t_us);
        }
        if count != summary.rows || receipt != summary.last_receipt
            || dropped != summary.dropped || (manifest.profile.is_some() && gap_rows != summary.gap_rows)
            || (manifest.health.is_some() && !counts.reconciles(summary))
        {
            return Err(PackageError::InvalidJournal { stream, row: count });
        }
        self.gates.finish(stream)
    }

    /// A frames row: a selected monitor, the next slot of that monitor (or
    /// the end of a paused range that starts there) and, when encoded, the
    /// next frame of its listed segment.
    fn check_frame_row(&mut self, value: &Value, error: impl Fn() -> PackageError + Copy) -> PackageResult<()> {
        let row = FrameRow::deserialize(value).map_err(|_| error())?;
        if !row.valid_capture_provenance()
            || !self.reader.manifest.selected_displays.contains(&row.monitor)
            || row.frame_id.is_some_and(|frame| frame.monitor != row.monitor)
            || row.geometry.is_some_and(|geometry| geometry.id.monitor != row.monitor
                || Some(geometry.id.epoch) != row.geometry_version)
        {
            return Err(error());
        }
        let slots = self.monitor_slots.entry(row.monitor).or_default();
        let resumed = || self.paused_slots.get(&row.monitor).and_then(|ranges| ranges.get(&slots.next)) == Some(&row.slot);
        if self.strict && row.slot != slots.next && !resumed() {
            return Err(error());
        }
        slots.next = row.slot.checked_add(1).ok_or_else(error)?;
        slots.rows += 1;
        slots.encoded += u64::from(row.encoded);
        if !row.encoded {
            if row.reason.is_none() || row.segment.is_some() || row.frame_in_segment.is_some()
                || row.pts_100ns.is_some() || row.duration_100ns.is_some() || row.media_fragments.is_some()
            {
                return Err(error());
            }
            return Ok(());
        }
        let scalar;
        let fragments = if let Some(fragments) = row.media_fragments.as_deref() {
            if self.reader.manifest.version < 7 || fragments.is_empty() || row.segment.is_some()
                || row.frame_in_segment.is_some() || row.pts_100ns.is_some() || row.duration_100ns.is_some() {
                return Err(error());
            }
            fragments
        } else {
            scalar = [super::manifest::MediaFragment { segment: row.segment.ok_or_else(error)?,
                frame_in_segment: row.frame_in_segment.ok_or_else(error)?, pts_100ns: row.pts_100ns.ok_or_else(error)?,
                duration_100ns: row.duration_100ns.ok_or_else(error)? }];
            &scalar
        };
        let mut prior_end = None;
        for fragment in fragments {
        let id = fragment.segment;
        let progress = self.segments.get_mut(&(row.monitor, id)).ok_or_else(error)?;
        let pts = fragment.pts_100ns;
        let duration = fragment.duration_100ns;
        if duration <= 0 { return Err(error()); }
        let first = progress.frames == 0;
        if row.reason.is_some() || row.frame_id.is_none() || fragment.frame_in_segment != progress.frames
            || (first && pts.unsigned_abs() > 10_000)
            || progress.last_pts.is_some_and(|previous| pts <= previous)
        {
            return Err(error());
        }
        if let Some(encoding) = progress.summary.encoding.as_ref()
            && (row.admission_epoch != encoding.admission_epoch
                || (first && (row.frame_id != Some(encoding.first_frame)
                    || row.geometry_version != Some(encoding.first_geometry))))
        {
            return Err(error());
        }
        progress.frames = progress.frames.checked_add(1).ok_or_else(error)?;
        progress.last_pts = Some(pts);
        progress.end_100ns = pts.checked_add(duration).ok_or_else(error)?;
        if progress.frames > progress.summary.frame_count {
            return Err(error());
        }
        let absolute = progress.summary.common_start_us.0.checked_mul(10).and_then(|start| start.checked_add(pts)).ok_or_else(error)?;
        if prior_end.is_some_and(|end| absolute < end) { return Err(error()); }
        prior_end = Some(absolute.checked_add(duration).ok_or_else(error)?);
        }
        Ok(())
    }

    fn image(&mut self, artifact: Option<ArtifactRef>, still: bool,
        row_error: impl Fn() -> PackageError) -> PackageResult<[u32; 2]> {
        let artifact = artifact.ok_or_else(&row_error)?;
        if !matches!((artifact.kind, still), (ArtifactKind::StillImage(_), true) | (ArtifactKind::CursorImage(_), false)) {
            return Err(row_error());
        }
        if artifact.attempt != *self.reader.layout.id() { return Err(PackageError::WrongAttempt); }
        if let Some((_, size)) = self.images.iter().find(|(kind, _)| *kind == artifact.kind) { return Ok(*size); }
        #[cfg(test)] { self.image_reads += 1; }
        let kind = artifact.kind;
        let size = self.reader.validate_image(Some(artifact), still, row_error)?;
        if self.images.len() == 32 { self.images.pop_front(); }
        self.images.push_back((kind, size));
        Ok(size)
    }

    /// A still or dropped-still row at `seq`: its event reference names an
    /// input action row (gate 2), and the images it names are inventoried.
    fn check_still_row(
        &mut self, kind: RowKind, value: &Value, seq: u64, error: impl Fn() -> PackageError + Copy,
    ) -> PackageResult<()> {
        let reader = self.reader;
        let manifest = &reader.manifest;
        if let Some(event) = value.get("event_ref").filter(|value| !value.is_null()) {
            let event = EventRef::deserialize(event).map_err(|_| error())?;
            let input = manifest.streams.get(&StreamId::Input);
            if event.stream != StreamId::Input || event.seq.0 == 0
                || input.is_some_and(|summary| event.seq.0 > summary.rows) || (self.strict && input.is_none())
            {
                return Err(error());
            }
            if input.is_some() && !self.gates.action(event.seq.0) {
                return Err(PackageError::GateViolation { gate: 2, stream: StreamId::Stills, row: seq,
                    reason: "the event reference names no input action row" });
            }
        }
        // Still files are relative to `raw/`, where the journal lives (D-1).
        let file = value["file"].as_str();
        let journal_image = |file: &str| ArtifactKind::from_journal_file(file)
            .map(|kind| ArtifactRef { attempt: manifest.attempt_id.clone(), kind });
        if kind == RowKind::Still {
            let geometry = GeometryId::deserialize(&value["geometry"]).map_err(|_| error())?;
            let frame = FrameId::deserialize(&value["frame"]["id"]).map_err(|_| error())?;
            if frame.monitor != geometry.monitor || !manifest.selected_displays.contains(&frame.monitor) {
                return Err(error());
            }
            let size = self.image(journal_image(file.ok_or_else(error)?), true, error)?;
            if value["width"].as_u64() != Some(u64::from(size[0]))
                || value["height"].as_u64() != Some(u64::from(size[1]))
            {
                return Err(error());
            }
        }
        // IMG-2: a seen image is named only when it differs from the row's image.
        for field in ["frame", "seen_frame"] {
            if let Some(source) = value[field].get("capture_source") {
                SelectedSourceKind::deserialize(source).map_err(|_| error())?;
            }
        }
        if let Some(seen) = value.get("seen_file") {
            let seen = seen.as_str().filter(|seen| Some(*seen) != file).ok_or_else(error)?;
            self.image(journal_image(seen), true, error)?;
        }
        Ok(())
    }

    /// A cursor asset row: an available asset names inventoried cursor images
    /// of one size; an unavailable one names none.
    fn check_cursor_asset(&mut self, value: &Value, error: impl Fn() -> PackageError + Copy) -> PackageResult<()> {
        let reader = self.reader;
        let image = &value["image"];
        match (value["available"].as_bool(), image["png"].as_str()) {
            (Some(true), Some(png)) => {
                let size = self.image(reader.artifact_for_uri(png), false, error)?;
                if let Some(mask) = image["xor_mask"].as_str() {
                    if self.image(reader.artifact_for_uri(mask), false, error)? != size {
                        return Err(error());
                    }
                } else if !image["xor_mask"].is_null() {
                    return Err(error());
                }
            }
            (Some(false), None) if image.is_null() => {}
            _ => return Err(error()),
        }
        Ok(())
    }

    /// Every listed segment and monitor slot of a complete attempt was journaled.
    fn finish(self) -> PackageResult<()> {
        (self.check)().map_err(|error| PackageError::io(PackageOperation::ReadArtifact, error))?;
        if self.strict && (self.segments.values().any(|progress| {
            progress.frames != progress.summary.frame_count || progress.end_100ns != progress.summary.local_end_100ns
        }) || self.reader.manifest.monitor_video.iter().any(|video| {
            self.monitor_slots.get(&video.monitor).map_or((0, 0), |slots| (slots.rows, slots.encoded)) != (video.slots, video.encoded)
                || video.segments.iter().try_fold(0_u64, |sum, segment| sum.checked_add(segment.frame_count))
                    != Some(video.repaired_samples.unwrap_or(video.encoded))
        })) {
            return Err(PackageError::InvalidJournal { stream: StreamId::Frames, row: 0 });
        }
        Ok(())
    }
}

/// A pause from its cutoff to its resume receipt; an unresumed pause is open
/// to the end of the attempt.
#[derive(Clone, Copy)]
struct PauseInterval {
    cutoff: SessionTimeUs,
    resume: Option<SessionTimeUs>,
}

impl PauseInterval {
    fn contains(self, at: SessionTimeUs) -> bool {
        at > self.cutoff && self.resume.is_none_or(|resume| at < resume)
    }
}

/// A gate 3 candidate failure at `row`, with the span from `from` to `to` in
/// which the missing transition could lie.
struct Finding {
    row: u64,
    from: SessionTimeUs,
    to: SessionTimeUs,
    reason: &'static str,
}

/// Evidence of gates 2–4 gathered in the single journal pass (M1-10).
#[derive(Default)]
struct Gates {
    pauses: Vec<PauseInterval>,
    /// Sorted cutoffs with prefix maximum resume, built once after Context.
    /// Original pauses retain their order and endpoints for gate 3 consumers.
    pause_lookup: Vec<PauseInterval>,
    #[cfg(test)] pause_comparisons: std::cell::Cell<usize>,
    /// Whether the context journal is between a pause row and its resume row.
    paused: bool,
    /// Gate 3 excluded intervals: pause, blind, gap, discontinuity and suppression.
    excluded: Vec<(SessionTimeUs, SessionTimeUs)>,
    /// Gate 3 open presses by physical identity, with their row and receipt.
    presses: BTreeMap<crate::capture::input::HeldIdentity, (u64, SessionTimeUs)>,
    /// Gate 3 candidate failures, judged against `excluded` at the end of the input journal.
    findings: Vec<Finding>,
    /// The first pause cutoff the input journal has not passed yet.
    next_pause: usize,
    /// Gate 2: a bit per input row sequence that is an action row.
    actions: Vec<u64>,
    last_removed_seq: u64,
}

fn id_only(row: &Value) -> bool {
    row.as_object().is_some_and(|fields| fields.len() == 1 && fields.contains_key("seq"))
}

impl Gates {
    fn allow_reference(&mut self, seq: u64) {
        let index = usize::try_from(seq / 64).unwrap_or(usize::MAX);
        if self.actions.len() <= index { self.actions.resize(index.saturating_add(1), 0); }
        self.actions[index] |= 1 << (seq % 64);
    }

    fn removed(&mut self, seq: u64) {
        // Only the position survives. Never manufacture a time or a key identity.
        self.last_removed_seq = seq;
        self.allow_reference(seq);
    }

    fn action(&self, seq: u64) -> bool {
        usize::try_from(seq / 64).ok().and_then(|index| self.actions.get(index)).is_some_and(|bits| bits & (1 << (seq % 64)) != 0)
    }

    fn paused_at(&self, at: SessionTimeUs) -> bool {
        let end = self.pause_lookup.partition_point(|pause| {
            #[cfg(test)] self.pause_comparisons.set(self.pause_comparisons.get() + 1);
            pause.cutoff < at
        });
        end != 0 && self.pause_lookup[end - 1].contains(at)
    }

    fn row(&mut self, stream: StreamId, seq: u64, at: SessionTimeUs, kind: Option<RowKind>, value: &Value) -> PackageResult<()> {
        let violation = |gate, reason| Err(PackageError::GateViolation { gate, stream, row: seq, reason });
        let time = |field: &str| value[field].as_i64().map(SessionTimeUs);
        match kind {
            Some(RowKind::Gap) => self.excluded.extend(time("first_recv_t_us").zip(time("last_recv_t_us"))),
            Some(RowKind::Blind) => self.excluded.extend(time("start_us").zip(time("end_us"))),
            Some(RowKind::Discontinuity | RowKind::SuppressedInterval) => {
                self.excluded.extend(time("start_t_us").zip(time("end_t_us")));
            }
            _ => {}
        }
        // Gate 4: only boundary, loss and approval-free rows inside a pause interval.
        match stream {
            StreamId::Context => match kind {
                Some(RowKind::Pause) => {
                    self.pauses.push(PauseInterval { cutoff: time("cutoff_t_us").unwrap_or(at), resume: None });
                    self.paused = true;
                }
                Some(RowKind::Resume) => {
                    if let Some(pause) = self.pauses.last_mut() { pause.resume = Some(at); }
                    self.paused = false;
                }
                Some(kind) if kind.allowed_in_pause(stream) => {}
                Some(RowKind::Foreground) if value["approved"] == false => {}
                _ if self.paused => return violation(4, "a context row other than a boundary or loss row while paused"),
                _ => {}
            },
            StreamId::Input if self.paused_at(at) && !kind.is_some_and(|kind| kind.allowed_in_pause(stream)) =>
                return violation(4, "an input row inside a pause interval"),
            StreamId::Frames if kind.is_none() && time("pts_us").is_some_and(|slot| self.paused_at(slot)) =>
                return violation(4, "a frames row for a paused slot"),
            StreamId::Stills if matches!(kind, Some(RowKind::Still | RowKind::StillDropped)) && time("trigger_t_us").is_some_and(|trigger| self.paused_at(trigger)) =>
                return violation(4, "a still triggered inside a pause interval"),
            _ => {}
        }
        if stream != StreamId::Input { return Ok(()) }
        // A still may retain its original reference after the action was removed.
        // Deleted text and synthetic rows are not valid targets.
        if kind == Some(RowKind::Deleted) {
            let Some(fields) = value.as_object() else { return violation(2, "invalid deleted input row") };
            if fields.keys().any(|key| !matches!(key.as_str(), "seq" | "recv_t_us" | "kind" | "was_action"))
                || !value["was_action"].is_boolean()
            {
                return violation(2, "invalid deleted input row");
            }
            if value["was_action"] == true { self.excluded.push((at, at)); }
        }
        if (kind.is_some_and(RowKind::is_action) && value["synthetic"] != true)
            || (kind == Some(RowKind::Deleted) && value["was_action"] == true)
        {
            self.allow_reference(seq);
        }
        self.pass_pauses(Some(at));
        let Some(kind @ (RowKind::KeyDown | RowKind::KeyUp | RowKind::PointerDown | RowKind::PointerUp)) = kind else {
            return Ok(())
        };
        let synthetic = value["synthetic"] == true;
        let Some(identity) = kind.press_identity(value) else { return violation(3, "invalid press identity") };
        if matches!(kind, RowKind::KeyDown | RowKind::PointerDown) {
            // An autorepeat or an unknown repeat state (I4) does not open a press.
            let opens = synthetic || value.get("repeat").is_none_or(|repeat| *repeat == false);
            if opens && let Some((row, opened)) = self.presses.insert(identity, (seq, at))
                && row > self.last_removed_seq {
                self.findings.push(Finding { row, from: opened, to: at, reason: "a press has no release" });
            }
        } else if value["press_unavailable"] != true
            && crate::capture::input::unique_held(self.presses.keys(), identity)
                .and_then(|id| self.presses.remove(&id)).is_none() && !synthetic {
            self.findings.push(Finding {
                row: seq, from: at, to: at, reason: "a release has no press and no press_unavailable mark",
            });
        }
        Ok(())
    }

    /// Gate 3: a press open at a pause boundary must be closed there by a
    /// synthetic release. Passes every pause cutoff before `at`, or every
    /// remaining cutoff when `at` is `None`.
    fn pass_pauses(&mut self, at: Option<SessionTimeUs>) {
        while let Some(&PauseInterval { cutoff, .. }) = self.pauses.get(self.next_pause) && at.is_none_or(|at| at > cutoff) {
            // The span ends before the cutoff: the pause itself must not excuse it.
            let before = SessionTimeUs(cutoff.0.saturating_sub(1));
            for &(row, opened) in self.presses.values().filter(|(_, opened)| *opened < cutoff) {
                if row <= self.last_removed_seq { continue; }
                self.findings.push(Finding { row, from: opened, to: before, reason: "a press stays open across a pause boundary" });
            }
            self.presses.retain(|_, (_, opened)| *opened >= cutoff);
            self.next_pause += 1;
        }
    }

    fn finish(&mut self, stream: StreamId) -> PackageResult<()> {
        match stream {
            StreamId::Context => {
                let end = SessionTimeUs(i64::MAX);
                self.excluded.extend(self.pauses.iter().map(|pause| (pause.cutoff, pause.resume.unwrap_or(end))));
                self.pause_lookup.clone_from(&self.pauses);
                self.pause_lookup.sort_unstable_by_key(|pause| pause.cutoff);
                for index in 1..self.pause_lookup.len() {
                    // None is an open end, not the finite i64::MAX timestamp.
                    self.pause_lookup[index].resume = match (self.pause_lookup[index - 1].resume, self.pause_lookup[index].resume) {
                        (Some(previous), Some(current)) => Some(previous.max(current)),
                        _ => None,
                    };
                }
            }
            StreamId::Input => {
                // A press opened before a pause cutoff that no later row passed (a Stop while paused).
                self.pass_pauses(None);
                let open = std::mem::take(&mut self.presses);
                let end = SessionTimeUs(i64::MAX);
                let removed = self.last_removed_seq;
                self.findings.extend(open.into_values().filter(|(row, _)| *row > removed).map(|(row, opened)| {
                    Finding { row, from: opened, to: end, reason: "a press has no release" }
                }));
                self.findings.sort_unstable_by_key(|finding| finding.row);
                // A finding is excused when an excluded interval overlaps the span in which its missing transition could lie.
                // All context and input exclusions are present now. Prefix
                // maxima preserve nested/overlapping ranges and arbitrary
                // finding order without a second interval collection.
                self.excluded.sort_unstable_by_key(|(start, _)| *start);
                for index in 1..self.excluded.len() {
                    self.excluded[index].1 = self.excluded[index].1.max(self.excluded[index - 1].1);
                }
                let excluded = |from: SessionTimeUs, to: SessionTimeUs| {
                    let end = self.excluded.partition_point(|(start, _)| *start <= to);
                    end != 0 && from <= self.excluded[end - 1].1
                };
                if let Some(finding) = self.findings.iter().find(|finding| !excluded(finding.from, finding.to)) {
                    return Err(PackageError::GateViolation { gate: 3, stream, row: finding.row, reason: finding.reason });
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Run the actual input pairing gate on a synthetic, receipt-ordered stream.
#[cfg(test)]
pub(crate) fn check_input_pairs(rows: &[(SessionTimeUs, Value)]) -> bool {
    let mut gates = Gates::default();
    for (index, (at, row)) in rows.iter().enumerate() {
        if id_only(row) {
            gates.removed(index as u64 + 1);
            continue;
        }
        let kind = RowKind::parse(row["kind"].as_str().unwrap());
        gates.row(StreamId::Input, index as u64 + 1, *at, Some(kind), row).unwrap();
    }
    match gates.finish(StreamId::Input) {
        Ok(()) => true,
        Err(PackageError::GateViolation { gate: 3, .. }) => false,
        Err(error) => panic!("unexpected validation failure: {error:?}"),
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn r17_id_only_pairing_scope() {
        let at = SessionTimeUs(10);
        let down = json!({"kind":"key_down","vk":65});
        assert!(check_input_pairs(&[(at,down.clone()),(at,json!({"seq":2}))]));
        assert!(!check_input_pairs(&[(at,json!({"seq":1})),(at,down)]));
        assert!(!check_input_pairs(&[(at,json!({"seq":1})),(at,json!({"kind":"key_up","vk":65}))]));
    }

    #[test]
    fn deleted_rows_keep_only_existing_action_references() {
        let mut gates = Gates::default();
        for (seq, was_action) in [(1_u64, true), (2, false)] {
            let value = json!({"seq":seq,"recv_t_us":12,"kind":"deleted","was_action":was_action});
            gates.row(StreamId::Input, seq, SessionTimeUs(12), Some(RowKind::Deleted), &value).unwrap();
            assert_eq!(gates.action(seq), was_action);
        }
        let leaked = json!({"seq":3,"recv_t_us":13,"kind":"deleted","was_action":true,"vk":65});
        assert!(gates.row(StreamId::Input, 3, SessionTimeUs(13), Some(RowKind::Deleted), &leaked).is_err());
        assert!(!gates.action(3));
    }

    #[test]
    fn pause_lookup_matches_linear_for_overlaps_open_ends_and_arbitrary_order() {
        for ranges in [
            vec![(20, Some(25)), (2, Some(100)), (5, Some(6)), (100, Some(100)), (10, Some(5)), (-10, Some(-5))],
            vec![(0, Some(i64::MAX)), (40, None), (40, Some(41)), (i64::MAX, None)],
            vec![(0, Some(i64::MAX)), (i64::MIN, Some(-2))],
            vec![],
        ] {
            let mut gates = Gates::default();
            gates.pauses = ranges.iter().map(|(cutoff, resume)| PauseInterval {
                cutoff: SessionTimeUs(*cutoff), resume: resume.map(SessionTimeUs),
            }).collect();
            gates.finish(StreamId::Context).unwrap();
            let unchanged: Vec<_> = gates.pauses.iter().map(|pause| (pause.cutoff.0, pause.resume.map(|end| end.0))).collect();
            assert_eq!(unchanged, ranges);
            for at in (-12..145).rev().chain([i64::MIN, i64::MAX, 0, 100, -1, 25, 2]) {
                let expected = gates.pauses.iter().any(|pause| pause.contains(SessionTimeUs(at)));
                assert_eq!(gates.paused_at(SessionTimeUs(at)), expected, "at={at} ranges={ranges:?}");
            }
        }
    }

    #[test]
    fn r17_pairing_pause_resume() {
        for (down, up, field, code) in [("key_down", "key_up", "vk", 0xa2),
            ("pointer_down", "pointer_up", "button", 1)] {
            let run = |close: bool, known: bool| {
                let mut gates = Gates::default();
                gates.row(StreamId::Context, 1, SessionTimeUs(10), Some(RowKind::Pause),
                    &json!({"cutoff_t_us":10})).unwrap();
                gates.row(StreamId::Context, 2, SessionTimeUs(20), Some(RowKind::Resume), &json!({})).unwrap();
                gates.finish(StreamId::Context).unwrap();
                let mut send = |t: i64, kind: &str, synthetic: bool, device: bool| {
                    let mut row = json!({"kind":kind,"synthetic":synthetic});
                    row[field] = json!(code);
                    if synthetic { row["boundary"] = json!(if t == 10 { "pause" } else { "synchronization" }); }
                    row["device"] = if device { json!({"status":"observed","detail":4}) }
                        else { json!({"status":"unavailable","detail":"not_observed"}) };
                    gates.row(StreamId::Input, t as u64, SessionTimeUs(t), Some(RowKind::parse(kind)), &row).unwrap();
                };
                send(1, down, false, true);
                if close { send(10, up, true, true); }
                send(20, down, true, known);
                send(25, up, false, true);
                gates.finish(StreamId::Input)
            };
            assert!(run(true, true).is_ok());
            assert!(matches!(run(false, true), Err(PackageError::GateViolation { gate: 3, row: 1, .. })));
            assert!(run(true, false).is_ok());
        }
    }

    #[test]
    fn pause_lookup_is_ready_after_context_for_input_frames_and_stills() {
        assert_eq!(STREAMS[0], StreamId::Context);
        for at in [0, 1, 19, 20, 30, -1] {
            for stream in [StreamId::Input, StreamId::Frames, StreamId::Stills] {
                let mut gates = Gates::default();
                gates.row(StreamId::Context, 1, SessionTimeUs(10), Some(RowKind::Pause), &json!({"cutoff_t_us": 0})).unwrap();
                gates.row(StreamId::Context, 2, SessionTimeUs(20), Some(RowKind::Resume), &json!({})).unwrap();
                gates.finish(StreamId::Context).unwrap();
                let kind = match stream { StreamId::Input => Some(RowKind::KeyDown), StreamId::Stills => Some(RowKind::Still), _ => None };
                let result = gates.row(stream, 1, SessionTimeUs(at), kind, &json!({"pts_us": at, "trigger_t_us": at, "vk": 42}));
                assert_eq!(result.is_err(), at > 0 && at < 20, "{stream:?} at={at}");
            }
        }
        let gates = Gates::default();
        assert!(!gates.paused_at(SessionTimeUs(1)), "missing/empty Context has no pauses");
    }

    #[test]
    fn pause_lookup_many_pauses_keeps_logarithmic_comparison_count() {
        let mut gates = Gates::default();
        gates.pauses = (0..4096).map(|index| PauseInterval {
            cutoff: SessionTimeUs(index * 4), resume: Some(SessionTimeUs(index * 4 + 2)),
        }).collect();
        gates.finish(StreamId::Context).unwrap();
        for at in (0..16386).rev() {
            gates.pause_comparisons.set(0);
            let expected = gates.pauses.iter().any(|pause| pause.contains(SessionTimeUs(at)));
            assert_eq!(gates.paused_at(SessionTimeUs(at)), expected);
            assert!(gates.pause_comparisons.get() <= 14, "at={at}: {} comparisons", gates.pause_comparisons.get());
        }
        assert_eq!(gates.pause_lookup.len(), gates.pauses.len());
    }

    #[test]
    fn video_provenance_accepts_legacy_and_requires_capture_identity_when_present() {
        let legacy = json!({ "monitor": 1, "slot": 0, "encoded": true, "admission_epoch": 1,
            "segment": 1, "frame_in_segment": 0, "pts_100ns": 0, "duration_100ns": 100,
            "frame_id": { "monitor": 1, "epoch": 1, "sequence": 1 }, "geometry_version": 1 });
        let read = |value: &Value| FrameRow::deserialize(value).unwrap();
        assert!(read(&legacy).valid_capture_provenance());
        let mut current = legacy.clone();
        current["approval_generation"] = json!(7);
        current["capture_source"] = json!("ordinary");
        current["source_t_us"] = json!(-10);
        current["capture_recv_t_us"] = json!(20);
        current["source_uncertainty_us"] = json!(4);
        let parsed = read(&current);
        assert!(parsed.valid_capture_provenance());
        assert_eq!(parsed.approval_generation, Some(7));
        assert_eq!(parsed.capture_source, Some(SelectedSourceKind::Ordinary));
        assert_eq!(parsed.source_t_us, Some(SessionTimeUs(-10)));
        assert_eq!(parsed.source_uncertainty_us, Some(crate::protocol::UncertaintyUs(4)));
        current["approval_generation"] = Value::Null;
        assert!(read(&current).valid_capture_provenance());
        for field in ["frame_id", "source_t_us", "capture_recv_t_us"] {
            let mut broken = current.clone(); broken[field] = Value::Null;
            assert!(!read(&broken).valid_capture_provenance(), "missing {field}");
        }
        current["approval_generation"] = json!(0);
        assert!(!read(&current).valid_capture_provenance());
        current["approval_generation"] = json!(7);
        current["source_uncertainty_us"] = Value::Null;
        assert!(read(&current).valid_capture_provenance());
        assert_eq!(read(&current).source_uncertainty_us, None, "no invented numeric uncertainty");
        current["capture_source"] = json!("elevated");
        assert_eq!(read(&current).capture_source, Some(SelectedSourceKind::Elevated));
        current["capture_source"] = json!("unknown");
        assert!(FrameRow::deserialize(&current).is_err());
    }
}

#[cfg(test)]
mod repeated_validation_tests {
    use super::*;
    use crate::package::tests::{complete_attempt, Scratch};

    #[test]
    fn r17_id_only_reader_and_still_target() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new("id-only-reader")?;
        complete_attempt(&scratch.0)?;
        let reader = PackageReader::open(&scratch.0)?;
        let path = scratch.0.join(crate::package::journal_file(StreamId::Input));
        let summary = StreamSummary { rows: 1, data_rows: 1, offered: 1, ..Default::default() };
        for (line, ok) in [(r#"{"seq":1}"#,true),(r#"{"seq":2}"#,false),
            (r#"{"seq":1,"vk":65}"#,false),(r#"{"seq":1,"recv_t_us":1}"#,false)] {
            fs::write(&path, format!("{line}\n"))?;
            let mut scan = JournalScan::new(&reader,&||Ok(()))?;
            assert_eq!(scan.journal(StreamId::Input,&summary).is_ok(), ok);
            assert_eq!(scan.gates.action(1),ok);
        }
        Ok(())
    }

    #[test]
    fn png_cache_reuses_headers_but_preserves_row_dimensions_type_and_pass_lifetime() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new("png-pass-cache")?;
        complete_attempt(&scratch.0)?;
        let reader = PackageReader::open(&scratch.0)?;
        let text = fs::read_to_string(scratch.0.join("raw/stills.jsonl"))?;
        let mut row: Value = serde_json::from_str(text.lines().next().unwrap())?;
        let error = || PackageError::InvalidJournal { stream: StreamId::Stills, row: 1 };
        let mut scan = JournalScan::new(&reader, &|| Ok(()))?;
        for stream in [StreamId::Context, StreamId::Input] {
            scan.journal(stream, &reader.manifest.streams[&stream])?;
        }
        for _ in 0..1000 { scan.check_still_row(RowKind::Still, &row, 1, error)?; }
        assert_eq!(scan.image_reads, 1);
        let artifact = reader.artifact_for_uri(&format!("raw/{}", row["file"].as_str().unwrap()));
        assert!(matches!(scan.image(artifact, false, error), Err(PackageError::InvalidJournal { .. })));
        row["width"] = Value::from(3);
        assert!(matches!(scan.check_still_row(RowKind::Still, &row, 1, error), Err(PackageError::InvalidJournal { .. })));
        drop(scan);
        fs::remove_file(scratch.0.join("raw").join(row["file"].as_str().unwrap()))?;
        row["width"] = Value::from(2);
        let mut new_scan = JournalScan::new(&reader, &|| Ok(()))?;
        for stream in [StreamId::Context, StreamId::Input] {
            new_scan.journal(stream, &reader.manifest.streams[&stream])?;
        }
        assert!(new_scan.check_still_row(RowKind::Still, &row, 1, error).is_err());
        Ok(())
    }

    #[test]
    fn png_cache_eviction_revalidates_and_never_grows_past_32() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new("png-cache-eviction")?;
        complete_attempt(&scratch.0)?;
        let mut reader = PackageReader::open(&scratch.0)?;
        let original = reader.manifest.images.as_ref().unwrap()[0].clone();
        let mut artifacts = Vec::new();
        for index in 0..33 {
            let file = format!("raw/images/{index:064x}.png");
            fs::copy(scratch.0.join(&original.file), scratch.0.join(&file))?;
            reader.manifest.images.as_mut().unwrap().push(ImageFile { file: file.clone(), ..original.clone() });
            artifacts.push(reader.artifact_for_uri(&file).unwrap());
        }
        reader.manifest.images.as_mut().unwrap().sort_by(|left, right| left.file.cmp(&right.file));
        let mut scan = JournalScan::new(&reader, &|| Ok(()))?;
        let error = || PackageError::InvalidManifest;
        for artifact in &artifacts { scan.image(Some(artifact.clone()), true, error)?; assert!(scan.images.len() <= 32); }
        assert_eq!(scan.image_reads, 33);
        fs::remove_file(reader.artifact_path(&artifacts[0])?)?;
        assert!(scan.image(Some(artifacts[0].clone()), true, error).is_err());
        assert_eq!(scan.image_reads, 34);
        assert_eq!(scan.images.len(), 32);
        Ok(())
    }

    #[test]
    fn gate3_exclusion_lookup_matches_linear_overlap_for_nonmonotonic_findings() {
        let intervals = [(20, 25), (2, 100), (5, 6), (130, 140), (100, 100), (-10, -5)];
        for from in (-12..145).rev() {
            for to in [from, from + 1, from + 20, 160] {
                let expected = intervals.iter().any(|(start, end)| *start <= to && from <= *end);
                let mut gates = Gates::default();
                gates.excluded = intervals.iter().map(|(start, end)| (SessionTimeUs(*start), SessionTimeUs(*end))).collect();
                gates.findings.push(Finding { row: 1, from: SessionTimeUs(from), to: SessionTimeUs(to), reason: "fixture" });
                assert_eq!(gates.finish(StreamId::Input).is_ok(), expected, "{from}..{to}");
            }
        }
    }
}
