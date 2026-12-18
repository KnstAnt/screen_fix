//! The metadata owner is the only live publisher of an attempt manifest.

use crate::package::diagnostics::cause::technical_error;

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{
    config::ResolvedCaptureConfig,
    protocol::{AttemptId, StreamId},
};

use super::{
    ArtifactKind, ArtifactRef, RAW_CURSORS, RAW_IMAGES, RAW_VIDEO,
    error::{PackageError, PackageOperation, PackageResult},
    journal::StreamSummary,
    manifest::{
        ActivityLoss, AttemptClock, AttemptManifest, CaptureDisposition, HealthSummary, ImageFile, InputCapture,
        MANIFEST_VERSION, MonitorCapture, MonitorVideo, PackageState, PngCounters, SourceEvidence,
        UndeliveredFrames,
    },
};

#[derive(Debug, Clone)]
pub(crate) struct AttemptLayout {
    id: AttemptId,
    root: PathBuf,
}

impl AttemptLayout {
    #[cfg(test)]
    pub(crate) fn still_fixture(root: PathBuf) -> Self {
        Self::new(AttemptId::new("still-burst-fixture").expect("valid fixture id"), root)
    }

    pub(super) fn new(id: AttemptId, root: PathBuf) -> Self {
        Self { id, root }
    }

    pub(crate) fn id(&self) -> &AttemptId {
        &self.id
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn path(&self, kind: ArtifactKind) -> PathBuf {
        self.root.join(ArtifactRef { attempt: self.id.clone(), kind }.relative_uri())
    }
}

/// The controller's fault outcome for one attempt.
pub(crate) struct AttemptFaults {
    /// The operation of the first attempt failure.
    pub(crate) failed_step: Option<&'static str>,
    pub(crate) activity_losses: Vec<ActivityLoss>,
    pub(crate) omitted_health: u64,
    pub(crate) undelivered_frames: Vec<UndeliveredFrames>,
}

pub(crate) struct MetadataOwner {
    layout: AttemptLayout,
    manifest: AttemptManifest,
}

pub(crate) enum PreparedRecording {
    Published(CaptureDisposition),
    Complete { pending: PathBuf, manifest: PathBuf },
}

impl PreparedRecording {
    pub(crate) fn publish(self, decision: impl FnOnce() -> io::Result<()>) -> PackageResult<CaptureDisposition> {
        match self {
            Self::Published(disposition) => Ok(disposition),
            Self::Complete { pending, manifest } => {
                crate::platform::windows::replace_manifest(&pending, &manifest, decision)
                    .map_err(|error| PackageError::io(PackageOperation::PublishManifest, error))?;
                Ok(CaptureDisposition::Recorded)
            }
        }
    }
}

impl MetadataOwner {
    pub(crate) fn create(
        config: &ResolvedCaptureConfig, disk: super::source::DiskPreflight, os: crate::platform::WindowsEvidence,
        log_input: crate::devlog::LogInput,
    ) -> PackageResult<Self> {
        use std::time::{SystemTime, UNIX_EPOCH};

        let attempts = config.output_root().join("attempts");
        fs::create_dir_all(&attempts).map_err(|e| PackageError::io(PackageOperation::CreateAttempt, e))?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let mut layout = None;
        for suffix in 0..32 {
            let candidate = format!("{stamp:x}-{:x}-{suffix:x}", std::process::id());
            let id = AttemptId::new(&candidate).map_err(|error| {
                PackageError::io(PackageOperation::CreateAttempt, io::Error::new(io::ErrorKind::InvalidInput, error))
            })?;
            let root = attempts.join(format!("attempt_{}", id.as_str()));
            match fs::create_dir(&root) {
                Ok(()) => {
                    // Development-only and not inventoried (`dev-log` feature).
                    crate::devlog::open(log_input, &root, config);
                    layout = Some(AttemptLayout { id, root });
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(PackageError::io(PackageOperation::CreateAttempt, e)),
            }
        }
        let layout = layout.ok_or_else(|| PackageError::io(
            PackageOperation::CreateAttempt, technical_error(io::ErrorKind::AlreadyExists, "Attempt IDs are already in use"),
        ))?;
        let owner = Self {
            manifest: AttemptManifest {
                approval_revision: None,                encoder_negotiation: None,
                version: MANIFEST_VERSION, attempt_id: layout.id.clone(),
                state: PackageState::Incomplete, capture: CaptureDisposition::Pending,
                selected_displays: config.monitors().iter().map(|selected| selected.id).collect(),
                profile: Some(config.into()), clock: None, os: Some(os), monitor_capture: Vec::new(), monitor_epochs: Vec::new(), failed_step: None,
                streams: Default::default(), health: None, monitor_video: Vec::new(), input_capture: None, input_registration: None, source_evidence: None, png: None, images: None, cursors: None,
                disk_preflight: Some(disk),
            },
            layout,
        };
        owner.publish(|| Ok(()))?;
        if let Err(error) = owner.create_layout() {
            let _ = owner.finish(Some(PackageOperation::CreateLayout.message()), Default::default(), Vec::new());
            return Err(error);
        }
        Ok(owner)
    }

    fn create_layout(&self) -> PackageResult<()> {
        for directory in [RAW_VIDEO, RAW_IMAGES, RAW_CURSORS] {
            fs::create_dir_all(self.layout.root.join(directory))
                .map_err(|e| PackageError::io(PackageOperation::CreateLayout, e))?;
        }
        for id in &self.manifest.selected_displays {
            fs::create_dir(self.layout.root.join(ArtifactKind::video_dir(*id)))
                .map_err(|e| PackageError::io(PackageOperation::CreateLayout, e))?;
        }
        Ok(())
    }

    pub(crate) fn layout(&self) -> &AttemptLayout {
        &self.layout
    }

    pub(crate) fn set_encoder_negotiation(&mut self, history: super::manifest::EncoderNegotiation) {
        self.manifest.encoder_negotiation = Some(history);
    }

    pub(crate) fn set_clock(&mut self, clock: Option<AttemptClock>) {
        self.manifest.clock = clock;
    }

    pub(crate) fn clock(&self) -> Option<&AttemptClock> {
        self.manifest.clock.as_ref()
    }

    pub(crate) fn set_monitor_capture(&mut self, monitors: Vec<MonitorCapture>, epochs: Vec<MonitorCapture>) {
        self.manifest.monitor_capture = monitors;
        self.manifest.monitor_epochs = epochs;
    }

    pub(crate) fn set_png(&mut self, png: Option<PngCounters>) {
        self.manifest.png = png;
    }

    /// The files reported by the PNG and cursor asset owners.
    pub(crate) fn set_image_inventory(&mut self, images: Option<Vec<ImageFile>>, cursors: Option<Vec<ImageFile>>) {
        let sorted = |mut files: Vec<ImageFile>| {
            files.sort_by(|left, right| left.file.cmp(&right.file));
            files.dedup_by(|left, right| left.file == right.file);
            files
        };
        self.manifest.images = images.map(sorted);
        self.manifest.cursors = cursors.map(sorted);
    }

    /// Call after all PNG, cursor, video and verifier owners have ended. Reuse
    /// this check after repair, before publishing the final manifest.
    pub(crate) fn reconcile_closed_media(&self, video: &[MonitorVideo], check: impl Fn() -> io::Result<()>) -> io::Result<()> {
        super::frozen::reconcile(&self.layout, video, self.manifest.images.as_deref(), self.manifest.cursors.as_deref(), check)
    }

    pub(crate) fn repair_images(&self) -> io::Result<&[ImageFile]> {
        let images = self.manifest.images.as_deref().ok_or_else(||
            technical_error(io::ErrorKind::Other, "Missing closed image inventory"))?;
        if self.manifest.cursors.is_none() {
            return Err(technical_error(io::ErrorKind::Other, "Missing closed cursor inventory"));
        }
        Ok(images)
    }

    /// All producers have joined. Completed repair already identified the surviving files.
    /// On other exits use the complete, closed Stills journal before unlinking anything.
    pub(crate) fn remove_unused_stills(&mut self, summary: Option<&StreamSummary>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        if self.manifest.approval_revision.is_some() { return Ok(()); }
        check()?;
        let directory = self.layout.root().join(RAW_IMAGES);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut candidates = std::collections::HashSet::new();
        let mut entries = entries;
        loop {
            check()?;
            let Some(entry) = entries.next() else { break; };
            let entry = entry?;
            if !entry.file_type()?.is_file() { continue; }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue; };
            let relative = format!("images/{name}");
            if matches!(ArtifactKind::from_journal_file(&relative), Some(ArtifactKind::StillImage(_))) {
                candidates.insert(relative);
            }
        }
        if candidates.is_empty() { return Ok(()); }
        let summary = summary.ok_or_else(|| technical_error(io::ErrorKind::InvalidData, "Missing closed Stills summary"))?;
        let journal = self.layout.path(ArtifactKind::Journal(StreamId::Stills));
        check()?;
        let prefix = super::journal::ReadablePrefix { rows: summary.rows, bytes: fs::metadata(&journal)?.len() };
        super::journal::exclude_still_references(&journal, prefix, &mut candidates, check)?;
        let mut error = None;
        let mut removed = std::collections::HashSet::new();
        for file in candidates {
            if let Err(expired) = check() {
                error.get_or_insert(expired);
                break;
            }
            match fs::remove_file(self.layout.root().join(super::RAW).join(&file)) {
                Ok(()) => { removed.insert(file); }
                Err(source) if source.kind() == io::ErrorKind::NotFound => { removed.insert(file); }
                Err(source) => { error.get_or_insert(source); }
            }
        }
        if let Some(images) = &mut self.manifest.images {
            images.retain(|image| super::raw_relative(&image.file).is_none_or(|file| !removed.contains(file)));
        }
        error.map_or(Ok(()), Err)
    }

    /// Staging filters the sorted, unique closed inventory in its original order.
    pub(crate) fn install_repaired_images(&mut self, images: Vec<ImageFile>) {
        self.manifest.images = Some(images);
    }

    /// Check a staged revision with the existing strict reader, without ever
    /// publishing a provisional Complete manifest on disk.
    pub(crate) fn validate_repair(&self, root: &Path, journals: &super::revocation::rows::JournalPaths,
        streams: &BTreeMap<StreamId, StreamSummary>,
        video: &[MonitorVideo], images: &[ImageFile], canonical: &[MonitorVideo], check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        check()?;
        let mut candidate: AttemptManifest = serde_json::from_value(serde_json::to_value(&self.manifest)
            .map_err(io::Error::other)?).map_err(io::Error::other)?;
        candidate.streams = streams.clone(); candidate.monitor_video = video.to_vec(); candidate.images = Some(images.to_vec());
        candidate.health = None;
        super::reader::PackageReader::for_repair(self.layout.root(), candidate).with_media_stage(root, journals, canonical).validate_gates_checked(check).map_err(io::Error::other)?;
        check()
    }

    pub(crate) fn set_approval_revision(&mut self, revision: u64) {
        self.manifest.approval_revision = Some(revision);
    }

    pub(crate) fn set_source_evidence(&mut self, evidence: Option<SourceEvidence>) {
        self.manifest.source_evidence = evidence.map(|mut evidence| {
            evidence.failure = evidence.failure.map(super::source::SourceFailure::without_report_detail);
            evidence.cleanup_failure = evidence.cleanup_failure.map(super::source::SourceFailure::without_report_detail);
            evidence
        });
    }

    pub(crate) fn set_input_capture(
        &mut self, input: Option<InputCapture>, registration: Option<crate::protocol::ipc::InputRegistration>,
    ) {
        self.manifest.input_capture = input;
        self.manifest.input_registration = registration;
    }

    pub(crate) fn finish(
        self,
        failed_step: Option<&'static str>,
        streams: BTreeMap<StreamId, StreamSummary>,
        video: Vec<MonitorVideo>,
    ) -> PackageResult<()> {
        let faults = AttemptFaults { failed_step, activity_losses: Vec::new(), omitted_health: 0, undelivered_frames: Vec::new() };
        self.finish_recording(faults, streams, video, || None, || {
            Err(technical_error(io::ErrorKind::Other, "Complete publication requires authorization"))
        }).map(|_| ())
    }

    pub(crate) fn finish_recording(
        self, faults: AttemptFaults, streams: BTreeMap<StreamId, StreamSummary>, video: Vec<MonitorVideo>,
        deadline: impl Fn() -> Option<Instant>, authorize_complete: impl FnOnce() -> io::Result<()>,
    ) -> PackageResult<CaptureDisposition> {
        self.prepare_recording(faults, streams, video, deadline)?.publish(authorize_complete)
    }

    /// The disposition follows §6.2 rule 4: any attempt failure, then a
    /// required video loss or the selected-monitor rule, then a required input
    /// loss or an input-certification shortfall. Auxiliary activity losses and
    /// recorded losses never change it; they appear only in `health`.
    pub(crate) fn prepare_recording(
        mut self,
        faults: AttemptFaults,
        streams: BTreeMap<StreamId, StreamSummary>,
        video: Vec<MonitorVideo>,
        deadline: impl Fn() -> Option<Instant>,
    ) -> PackageResult<PreparedRecording> {
        use super::diagnostics::FailureComponent;

        let AttemptFaults { failed_step, activity_losses, omitted_health, undelivered_frames } = faults;
        let video_loss = activity_losses.iter().any(|loss| loss.required(FailureComponent::Video));
        let input_loss = activity_losses.iter().any(|loss| loss.required(FailureComponent::InputHelper));
        self.manifest.health = Some(HealthSummary::new(&streams, activity_losses, omitted_health, undelivered_frames));
        self.manifest.streams = streams;
        let any_video = video.iter().any(|monitor| monitor.encoded != 0);
        // D-6 A: a selected monitor needs video in each interval in which it
        // was present and admitted; its absence does not affect Complete.
        let video_unavailable = video_loss
            || (any_video && self.manifest.selected_displays.iter().any(|id| {
                !video.iter().any(|monitor| monitor.monitor == *id && monitor.usable())
            }));
        let input_shortfall = self.manifest.clock.is_some() && self.manifest.input_capture.as_ref()
            .is_none_or(|input| input.uncertified_closing_tail.is_some());
        let input_unavailable = input_loss || input_shortfall;
        let approval_suppressed = video.iter().any(|monitor| monitor.slots != 0)
            && video.iter().all(|monitor| monitor.approval_suppressed == monitor.slots);
        self.manifest.monitor_video = video;
        self.manifest.capture = if failed_step.is_some() {
            CaptureDisposition::Failed
        } else if video_unavailable {
            CaptureDisposition::VideoUnavailable
        } else if input_unavailable {
            CaptureDisposition::InputUnavailable
        } else if any_video {
            CaptureDisposition::Recorded
        } else if approval_suppressed {
            CaptureDisposition::ApprovalSuppressed
        } else {
            CaptureDisposition::StoppedBeforeFirstFrame
        };
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=inventory_begin qpc={:?}", crate::platform::windows::clock::qpc().ok());
        let validation = (|| -> PackageResult<()> {
            let check = || {
                if deadline().is_some_and(|limit| Instant::now() >= limit) {
                    Err(technical_error(io::ErrorKind::TimedOut, "The closed media reconciliation deadline expired"))
                } else { Ok(()) }
            };
            let no_video_started = self.manifest.clock.is_none()
                && !self.manifest.streams.contains_key(&StreamId::Frames)
                && self.manifest.monitor_video.iter().all(|monitor| monitor.slots == 0 && monitor.encoded == 0 && monitor.segments.is_empty())
                && !super::frozen::has_video_files(&self.layout)
                    .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error))?;
            if !no_video_started {
                // Reuse the final reader and its bounded per-segment progress,
                // including fragments, before any deletion. Missing/partial
                // frames evidence is an error even for a failed attempt.
                let candidate: AttemptManifest = serde_json::from_value(serde_json::to_value(&self.manifest)
                    .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error.into()))?)
                    .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error.into()))?;
                super::reader::PackageReader::for_repair(self.layout.root(), candidate)
                    .retain_referenced_video(&mut self.manifest.monitor_video, &check)?;
            }
            if self.manifest.capture == CaptureDisposition::Recorded {
                self.manifest.validate_recorded_inventory()?;
                super::frozen::reconcile_images(&self.layout, self.manifest.images.as_deref(), self.manifest.cursors.as_deref(), &check)
                    .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error))?;
            }
            if !no_video_started {
                // The shared inventory validates all referenced extents first,
                // then performs this final physical pass; no second sweep follows.
                super::frozen::remove_unreferenced_video(&self.layout, &self.manifest.monitor_video, &check)
                    .map_err(|error| PackageError::io(PackageOperation::InspectArtifact, error))?;
            }
            Ok(())
        })();
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("stop", "phase=inventory_end qpc={:?} ok={}", crate::platform::windows::clock::qpc().ok(), validation.is_ok());
        self.manifest.failed_step = failed_step.map(str::to_owned);
        if validation.is_err() {
            self.manifest.capture = CaptureDisposition::Failed;
            self.manifest.failed_step.get_or_insert_with(|| "Reconcile the closed recording inventory".into());
        }
        if self.manifest.capture == CaptureDisposition::Recorded {
            self.manifest.state = PackageState::Complete;
        }
        if self.manifest.state == PackageState::Complete {
            validation?;
            let pending = self.layout.root.join("manifest.pending.json");
            self.write_manifest(&pending)?;
            return Ok(PreparedRecording::Complete { pending, manifest: self.layout.path(ArtifactKind::Manifest) });
        } else {
            let check_deadline = || {
                if deadline().is_some_and(|limit| Instant::now() >= limit) {
                    return Err(technical_error(io::ErrorKind::TimedOut, "The recording deadline expired"));
                }
                Ok(())
            };
            check_deadline().map_err(|error| PackageError::io(PackageOperation::PublishManifest, error))?;
            // A successful replacement is final (C6): no deadline is checked after it.
            self.publish(&check_deadline)?;
        }
        crate::devlog::devlog!("package", "manifest published state={:?} capture={:?} failed_step={:?} validation_ok={}",
            self.manifest.state, self.manifest.capture, self.manifest.failed_step, validation.is_ok());
        validation?;
        Ok(PreparedRecording::Published(self.manifest.capture))
    }

    fn publish(&self, before_replace: impl FnOnce() -> io::Result<()>) -> PackageResult<()> {
        let pending = self.layout.root.join("manifest.pending.json");
        self.write_manifest(&pending)?;
        let manifest = self.layout.path(ArtifactKind::Manifest);
        crate::platform::windows::replace_manifest(&pending, &manifest, before_replace)
            .map_err(|error| PackageError::io(PackageOperation::PublishManifest, error))
    }

    fn write_manifest(&self, path: &Path) -> PackageResult<()> {
        let mut file = File::create_new(path)
            .map_err(|e| PackageError::io(PackageOperation::CreateManifest, e))?;
        let encoded = serde_json::to_writer_pretty(&mut file, &self.manifest);
        encoded.map_err(|e| PackageError::io(PackageOperation::EncodeManifest, e.into()))?;
        file.write_all(b"\n").map_err(|e| PackageError::io(PackageOperation::EncodeManifest, e))?;
        file.sync_all().map_err(|e| PackageError::io(PackageOperation::FlushManifest, e))
    }

}

#[cfg(test)]
mod final_cleanup_tests {
    use super::*;
    use crate::package::{tests::{Scratch, complete_attempt}, reader::PackageReader};
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn fixture(name: &str) -> Result<(Scratch, MetadataOwner), Box<dyn std::error::Error>> {
        let scratch = Scratch::new(name)?;
        complete_attempt(&scratch.0)?;
        let mut manifest: AttemptManifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
        manifest.state = PackageState::Incomplete;
        let owner = MetadataOwner { layout: AttemptLayout::new(manifest.attempt_id.clone(), scratch.0.clone()), manifest };
        Ok((scratch, owner))
    }
    fn faults(failed_step: Option<&'static str>) -> AttemptFaults {
        AttemptFaults { failed_step, activity_losses: Vec::new(), omitted_health: 0, undelivered_frames: Vec::new() }
    }

    #[test]
    fn r17_large_manifest_round_trip() -> TestResult {
        let (scratch, mut owner) = fixture("large-manifest")?;
        owner.manifest.capture = CaptureDisposition::Failed;
        owner.manifest.failed_step = Some("x".repeat(16 * 1024 * 1024 + 1));
        owner.publish(|| Ok(()))?;
        let reader = PackageReader::open(&scratch.0)?;
        assert_eq!(reader.manifest().failed_step.as_ref().map(String::len), Some(16 * 1024 * 1024 + 1));
        Ok(())
    }

    #[test]
    fn denied_complete_never_replaces_the_prior_manifest() -> TestResult {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::TimedOut] {
            let (scratch, mut owner) = fixture("owner-denied-complete")?;
            owner.publish(|| Ok(()))?;
            let path = scratch.0.join("manifest.json");
            let before = fs::read(&path)?;
            let streams = std::mem::take(&mut owner.manifest.streams);
            let video = std::mem::take(&mut owner.manifest.monitor_video);
            let prepared = owner.prepare_recording(faults(None), streams, video, || None)?;
            let result = prepared.publish(|| Err(io::Error::from(kind)));
            assert!(matches!(result, Err(PackageError::Io {
                operation: PackageOperation::PublishManifest, source
            }) if source.kind() == kind));
            assert_eq!(fs::read(path)?, before);
        }
        let done = PreparedRecording::Published(CaptureDisposition::StoppedBeforeFirstFrame);
        assert_eq!(done.publish(|| panic!("already published"))?, CaptureDisposition::StoppedBeforeFirstFrame);
        Ok(())
    }

    #[test]
    fn failed_replacement_after_authorization_preserves_incomplete_manifest() -> TestResult {
        let (scratch, mut owner) = fixture("owner-authorized-replace-failure")?;
        owner.publish(|| Ok(()))?;
        let path = scratch.0.join("manifest.json");
        let before = fs::read(&path)?;
        assert_eq!(serde_json::from_slice::<AttemptManifest>(&before)?.state, PackageState::Incomplete);
        let streams = std::mem::take(&mut owner.manifest.streams);
        let video = std::mem::take(&mut owner.manifest.monitor_video);
        let prepared = owner.prepare_recording(faults(None), streams, video, || None)?;
        let pending = scratch.0.join("manifest.pending.json");
        assert_eq!(serde_json::from_slice::<AttemptManifest>(&fs::read(&pending)?)?.state, PackageState::Complete);
        let mut decisions = 0;
        let result = prepared.publish(|| {
            // Remove only the test's pending file before the real Windows replacement.
            fs::remove_file(&pending)?;
            decisions += 1;
            Ok(())
        });
        assert_eq!(decisions, 1);
        let Err(PackageError::Io { operation: PackageOperation::PublishManifest, source }) = result else {
            panic!("a failed replacement cannot return Recorded");
        };
        assert_eq!(source.kind(), io::ErrorKind::NotFound);
        assert!(source.raw_os_error().is_some());
        assert_eq!(fs::read(path)?, before);
        assert!(!pending.exists());
        Ok(())
    }

    #[test]
    fn final_owner_removes_only_unreferenced_video_before_complete() -> TestResult {
        let (scratch, mut owner) = fixture("owner-final-cleanup")?;
        let canonical = scratch.0.join("raw/video/m1/seg_000001.mp4");
        let bytes = fs::read(&canonical)?;
        let orphan = scratch.0.join("raw/video/m1/seg_000003.mp4");
        let part = orphan.with_extension("mp4.part");
        fs::write(&orphan, &bytes)?; fs::write(&part, b"unfinished")?;
        let streams = std::mem::take(&mut owner.manifest.streams);
        let video = std::mem::take(&mut owner.manifest.monitor_video);
        let mut authorized = false;
        let disposition = owner.finish_recording(faults(None), streams, video, || None, || {
            authorized = true;
            Ok(())
        })?;
        println!("PERF_STOP manifest authorized={authorized} disposition={disposition:?}");
        assert_eq!(disposition, CaptureDisposition::Recorded);
        assert!(!orphan.exists() && !part.exists());
        assert_eq!(fs::read(canonical)?, bytes);
        PackageReader::open(&scratch.0)?.validate_gates()?;
        Ok(())
    }

    #[test]
    fn absent_prestart_video_preserves_cancel_failure_but_not_corrupt_encoded_state() -> TestResult {
        for (case, failed_step, encoded) in [("cancel", None, 0), ("failed", Some("Original startup failure"), 0),
            ("corrupt", None, 1), ("failed-corrupt", Some("Original startup failure"), 1)] {
            let (scratch, mut owner) = fixture(&format!("owner-prestart-{case}"))?;
            owner.manifest.clock = None;
            owner.manifest.streams.remove(&StreamId::Frames);
            fs::remove_dir_all(scratch.0.join(RAW_VIDEO))?;
            fs::remove_file(scratch.0.join(super::super::journal_file(StreamId::Frames)))?;
            for monitor in &mut owner.manifest.monitor_video {
                monitor.slots = encoded; monitor.encoded = encoded; monitor.segments.clear();
                monitor.approval_suppressed = 0;
            }
            let streams = std::mem::take(&mut owner.manifest.streams);
            let video = std::mem::take(&mut owner.manifest.monitor_video);
            let result = owner.finish_recording(faults(failed_step), streams, video, || None,
                || Err(io::Error::other("prestart attempt must never publish Complete")));
            if encoded == 0 {
                assert_eq!(result?, if failed_step.is_some() { CaptureDisposition::Failed } else { CaptureDisposition::StoppedBeforeFirstFrame });
            } else { assert!(result.is_err()); }
            let saved: AttemptManifest = serde_json::from_slice(&fs::read(scratch.0.join("manifest.json"))?)?;
            assert_eq!(saved.state, PackageState::Incomplete);
            if let Some(first) = failed_step { assert_eq!(saved.failed_step.as_deref(), Some(first)); }
            if encoded != 0 { assert_eq!(saved.capture, CaptureDisposition::Failed); }
        }
        Ok(())
    }
}
