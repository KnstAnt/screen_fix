//! Private version transactions. Local segment IDs have bundle-local paths;
//! the final package owner assigns canonical IDs during exclusive installation.
use super::*;
use crate::package::{ArtifactKind, metadata::{SegmentSummary, MediaFragment},
    revocation::{mapping::Mapping, rows::{Rows, Writer}}};
use crate::protocol::{MonitorId, SegmentId};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
struct Ready { generation: u64, epoch: AdmissionEpoch }
#[derive(Serialize, Deserialize)]
struct Current { version: u64, fence: Option<SessionTimeUs>, video: MonitorVideo }
fn bundle(owner: &Handle, monitor: MonitorId, original: SegmentId) -> PathBuf {
    owner.0.root.join("bundles").join(format!("{}-{}", monitor.0, original.0))
}
fn media(root: &Path, monitor: MonitorId, segment: SegmentId) -> PathBuf {
    root.join(ArtifactKind::VideoSegment { monitor, segment }.relative_uri())
}
fn frames(root: &Path) -> PathBuf { root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri()) }
impl Handle {
    pub fn register_video(&self, summary: &SegmentSummary, index: &[super::super::slots::Row], grace: i64) -> io::Result<()> {
        if index.iter().all(|row| row.capture_source == Some(SelectedSourceKind::Elevated)) { return Ok(()); }
        self.check()?;
        let epoch = summary.encoding.as_ref().ok_or_else(invalid)?.admission_epoch;
        if index.is_empty() || index.len() as u64 != summary.frame_count
            || index.iter().any(|row| !row.encoded || row.capture_source != Some(SelectedSourceKind::Ordinary)
                || row.admission_epoch != epoch) { return Err(invalid()); }
        let mut registry = self.0.registration.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.closed { return Err(invalid()); }
        let generation = registry.generation.checked_add(1).ok_or_else(invalid)?;
        let root = bundle(self, summary.monitor, summary.segment);
        let version = root.join("0");
        fs::create_dir_all(version.join(ArtifactKind::video_dir(summary.monitor)))?;
        let mut writer = Writer::create(&frames(&version))?;
        for (sequence, row) in index.iter().enumerate() {
            self.check()?;
            let mut value = serde_json::to_value(row).map_err(io::Error::other)?;
            value["seq"] = Value::from(sequence as u64 + 1);
            value["recv_t_us"] = Value::from(row.receipt.0);
            value["decision_grace_us"] = Value::from(grace.unsigned_abs());
            writer.row(&value)?;
        }
        writer.finish(&|| self.check())?;
        let video = MonitorVideo { monitor: summary.monitor, fps: summary.encoding.as_ref().ok_or_else(invalid)?.fps,
            degraded: summary.encoding.as_ref().ok_or_else(invalid)?.software, slots: index.len() as u64,
            encoded: index.len() as u64, repaired_samples: None, approval_suppressed: 0, unavailable: false,
            counters: Default::default(), segments: vec![summary.clone()], intervals_without_video: 0,
            short_intervals_without_video: 0, open_interval: None };
        // The verifier already released/flushed this file. Ready is published
        // only after it has moved and CURRENT plus all sidecars are durable.
        fs::rename(media(self.root(), summary.monitor, summary.segment), media(&version, summary.monitor, summary.segment))?;
        write_json(&root.join("CURRENT.json"), &Current { version: 0, fence: None, video })?;
        write_json(&root.join("READY.json"), &Ready { generation, epoch })?;
        registry.generation = generation;
        drop(registry);
        self.wake();
        Ok(())
    }
    pub fn failure(&self, error: io::Error) -> super::super::ProbeError {
        let error = super::super::io_error("Maintain live correction ownership", error);
        self.0.worker.report_fault(crate::session::fault::FaultReport::attempt(
            &error.to_error(crate::package::diagnostics::FailureComponent::Video)));
        error
    }
}

pub(super) fn process(owner: &Handle, snapshot: &Snapshot, generation: u64) -> io::Result<WaitFor> {
    let mut waiting = WaitFor::default();
    for entry in fs::read_dir(owner.0.root.join("bundles"))? {
        owner.check()?;
        let root = entry?.path();
        let ready_path = root.join("READY.json");
        if !ready_path.exists() { continue; }
        let ready: Ready = read_json(&ready_path)?;
        if ready.generation > generation { continue; }
        let mut current: Current = read_json(&root.join("CURRENT.json"))?;
        let source = root.join(current.version.to_string());
        let epoch = owner.read_epoch(ready.epoch)?;
        let needed = match current.fence {
            Some(fence) => fence,
            None => repair::required_fence(&source, &current.video, &|| owner.check())?,
        };
        let pending = WaitFor::time(needed, snapshot.fence, epoch.end);
        if pending.pending() {
            waiting.merge(pending);
            continue;
        }
        let fence = current.fence.unwrap_or(snapshot.fence).min(snapshot.fence);
        let next = current.version.checked_add(1).ok_or_else(invalid)?;
        let stage = root.join(next.to_string());
        // A leftover version is an unfinished transaction, not permission to
        // overwrite or reuse an outcome whose commit status is unknown.
        fs::create_dir(&stage)?;
        fs::create_dir_all(stage.join("raw/video"))?;
        fs::create_dir(stage.join("work"))?;
        let mut history = snapshot.history(owner, ready.epoch, fence, &stage.join("history"))?;
        repair::withdraw_invalid_captures(&source, &mut history, &|| owner.check(), |id| owner.withdraw_capture(id))?;
        let mut mapping = Mapping::create(&stage.join("work"))?;
        let mut revised = vec![current.video.clone()];
        repair::stage_video(&source, &stage, &mut revised, &mut history, &mut mapping, &owner.0.worker, std::slice::from_ref(&current.video), owner.root())?;
        if !mapping.changed()? {
            drop(mapping); drop(history);
            fs::remove_dir_all(&stage)?;
            if current.fence.is_none() {
                current.fence = Some(fence);
                replace_json(&root.join("CURRENT.json"), &current, &|| owner.check())?;
            }
            continue;
        }
        repair::stage_frames(&source, &stage, &mut revised, &mut mapping, &mut history, &owner.0.worker)?;
        drop(mapping); drop(history);
        let video = revised.pop().ok_or_else(invalid)?;
        normalize_frames(&stage, &|| owner.check())?;
        let next = Current { version: next, fence: Some(fence), video };
        replace_json(&root.join("CURRENT.json"), &next, &|| owner.check())?;
        // CURRENT now owns the verified replacements and their exact mapping.
        // Physical removal is part of successful live correction, not deferred
        // until Stop. Any failure propagates and forbids Complete.
        fs::remove_dir_all(&source)?;
        crate::devlog::devlog!("approval_repair", "action=live_committed monitor={} bundle={} version={} samples={}",
            next.video.monitor.0, root.display(), next.version, next.video.repaired_samples.unwrap_or(next.video.encoded));
    }
    Ok(waiting)
}
fn normalize_frames(root: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    let input = frames(root);
    let output = input.with_extension("direct.pending");
    let mut rows = Rows::open(&input)?;
    let mut writer = Writer::create(&output)?;
    while let Some(mut row) = rows.next(check)? {
        if let Some(value) = row.as_object_mut().ok_or_else(invalid)?.remove("media_fragments") {
            let parts: Vec<MediaFragment> = serde_json::from_value(value).map_err(io::Error::other)?;
            if parts.len() != 1 { return Err(invalid()); }
            direct(&mut row, &parts[0])?;
        }
        writer.row(&row)?;
    }
    writer.finish(check)?;
    drop(rows);
    super::super::replace_manifest(&output, &input, check)
}
fn direct(row: &mut Value, part: &MediaFragment) -> io::Result<()> {
    row["segment"] = serde_json::to_value(part.segment).map_err(io::Error::other)?;
    row["frame_in_segment"] = part.frame_in_segment.into();
    row["pts_100ns"] = part.pts_100ns.into();
    row["duration_100ns"] = part.duration_100ns.into();
    Ok(())
}

pub(super) fn install(owner: &Handle, video: &mut [MonitorVideo],
    streams: &mut std::collections::BTreeMap<StreamId, StreamSummary>) -> io::Result<()> {
    let check = || owner.check();
    check()?;
    let mut overlays = std::collections::BTreeMap::new();
    for monitor in video.iter_mut() {
        let mapping_dir = owner.0.root.join(format!("install-{}", monitor.monitor.0));
        fs::create_dir(&mapping_dir)?;
        let mut mapping = Mapping::create(&mapping_dir)?;
        let originals = std::mem::take(&mut monitor.segments);
        let mut next = originals.iter().map(|s| s.segment.0).max().unwrap_or(0);
        for original in originals {
            check()?;
            let root = bundle(owner, monitor.monitor, original.segment);
            if !root.exists() {
                // Elevated media retain their established publication owner.
                if !media(owner.root(), monitor.monitor, original.segment).is_file() { return Err(invalid()); }
                monitor.segments.push(original);
                continue;
            }
            let _: Ready = read_json(&root.join("READY.json"))?;
            let current: Current = read_json(&root.join("CURRENT.json"))?;
            let source = root.join(current.version.to_string());
            // Every successful version transaction removed its predecessor.
            // A leftover version/pending descriptor forbids silent publication.
            for entry in fs::read_dir(&root)? {
                check()?;
                let entry = entry?;
                let name = entry.file_name().into_string().map_err(|_| invalid())?;
                if name != "READY.json" && name != "CURRENT.json" && name != current.version.to_string() { return Err(invalid()); }
            }
            let mut ids = std::collections::BTreeMap::new();
            for mut segment in current.video.segments {
                check()?;
                let local = segment.segment;
                let canonical = if current.version == 0 && local == original.segment { original.segment } else {
                    next = next.checked_add(1).ok_or_else(invalid)?;
                    SegmentId(next)
                };
                let destination = media(owner.root(), monitor.monitor, canonical);
                if destination.exists() { return Err(invalid()); }
                fs::rename(media(&source, monitor.monitor, local), &destination)?;
                ids.insert(local, canonical);
                segment.segment = canonical;
                monitor.segments.push(segment);
            }
            let mut rows = Rows::open(&frames(&source))?;
            while let Some(row) = rows.next(&check)? {
                let slot = row["slot"].as_u64().and_then(|slot| slot.checked_add(1)).ok_or_else(invalid)?;
                mapping.withdraw(slot)?;
                if row["encoded"] != false {
                    let local: SegmentId = serde_json::from_value(row["segment"].clone()).map_err(io::Error::other)?;
                    mapping.append(slot, MediaFragment { segment: *ids.get(&local).ok_or_else(invalid)?,
                        frame_in_segment: row["frame_in_segment"].as_u64().ok_or_else(invalid)?,
                        pts_100ns: row["pts_100ns"].as_i64().ok_or_else(invalid)?,
                        duration_100ns: row["duration_100ns"].as_i64().ok_or_else(invalid)? })?;
                }
            }
        }
        monitor.segments.sort_by_key(|s| s.segment);
        monitor.repaired_samples = Some(monitor.segments.iter().try_fold(0_u64, |sum, s|
            sum.checked_add(s.frame_count).ok_or_else(invalid))?);
        overlays.insert(monitor.monitor, mapping);
    }
    let input = frames(owner.root());
    let output = input.with_extension("live.pending");
    let mut rows = Rows::open(&input)?;
    let mut writer = Writer::create(&output)?;
    repair::reset_frame_counts(video);
    while let Some(mut row) = rows.next(&check)? {
        let monitor: MonitorId = serde_json::from_value(row["monitor"].clone()).map_err(io::Error::other)?;
        let slot = row["slot"].as_u64().and_then(|slot| slot.checked_add(1)).ok_or_else(invalid)?;
        if let Some(parts) = overlays.get_mut(&monitor).ok_or_else(invalid)?.get(slot)? {
            if parts.is_empty() { repair::withdraw_frame(&mut row)?; }
            else if parts.len() == 1 { direct(&mut row, &parts[0])?; }
            else { return Err(invalid()); }
        }
        repair::count_frame(&row, video)?;
        writer.row(&row)?;
    }
    for monitor in video { monitor.close_interval(); }
    writer.finish(&check)?;
    drop(rows);
    super::super::replace_manifest(&output, &input, &check)?;
    let original = streams.get(&StreamId::Frames).ok_or_else(invalid)?.clone();
    streams.insert(StreamId::Frames, crate::package::revocation::rows::summarize(&input, StreamId::Frames, original, &check)?);
    // Keep image withdrawals until final accepted-tail repair consumes them.
    fs::remove_dir_all(owner.0.root.join("bundles"))?;
    check()
}
