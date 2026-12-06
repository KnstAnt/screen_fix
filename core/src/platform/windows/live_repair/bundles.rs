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
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Dependency { generation: u64, epoch: AdmissionEpoch, capture: crate::package::revocation::timeline::Bounds, through: Option<SessionTimeUs> }
fn identity(monitor: MonitorId, original: SegmentId) -> String { format!("{}-{}", monitor.0, original.0) }
fn parse_identity(name: &str) -> io::Result<(MonitorId,SegmentId)> {
    let (a,b) = name.split_once('-').ok_or_else(invalid)?;
    let (monitor,segment) = (a.parse::<u32>().map_err(|_| invalid())?, b.parse::<u32>().map_err(|_| invalid())?);
    let value = (MonitorId(monitor),SegmentId(segment));
    // Display IDs are zero-based; only segment numbering starts at one.
    if identity(value.0,value.1) != name || segment == 0 { return Err(invalid()); } Ok(value)
}
fn mark(path: &Path) -> io::Result<()> {
    match crate::platform::windows::trace_result!(BundleMarkCreate, [0; 3], { fs::File::create_new(path) }) {
        Ok(file) => crate::platform::windows::trace_result!(BundleMarkSync, [0; 3], { file.sync_all() }),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            #[cfg(feature = "dev-log")]
            crate::platform::windows::video_diagnostics::owner_record(crate::platform::windows::video_diagnostics::Stage::BundleMarkExisting, std::time::Duration::ZERO, [0; 3]);
            Ok(())
        }, Err(error) => Err(error) }
}
pub(super) fn dirty(owner: &Handle, name: &str, withdrawal: bool) -> io::Result<()> {
    parse_identity(name)?;
    mark(&owner.0.root.join("dirty-video").join(format!("{name}-{}", if withdrawal { "w" } else { "h" })))
}
pub(super) fn dirty_epoch(root: &Path, epoch: u64, impact: Option<SessionTimeUs>) -> io::Result<()> {
    let links = root.join("epoch-video").join(epoch.to_string());
    if !links.try_exists()? { return Ok(()); }
    for link in fs::read_dir(links)? {
        let name = link?.file_name().into_string().map_err(|_| invalid())?; let (monitor,segment)=parse_identity(&name)?;
        let dependency: Dependency = read_json(&root.join("bundles").join(identity(monitor,segment)).join("DEPENDENCY.json"))?;
        if dependency.epoch.0 != epoch { return Err(invalid()); }
        if impact.is_some_and(|at| dependency.through.is_some_and(|through| at >= through) && at > dependency.capture.latest) { continue; }
        mark(&root.join("dirty-video").join(format!("{name}-h")))?;
    }
    Ok(())
}
pub(super) fn frame_links(owner: &Handle, id: crate::protocol::FrameId) -> PathBuf {
    owner.0.root.join("frame-links").join(format!("{}-{}-{}",id.monitor.0,id.epoch.0,id.sequence.0))
}
fn publish_dependencies(owner: &Handle, root: &Path, monitor: MonitorId, segment: SegmentId,
    generation: u64, epoch: AdmissionEpoch, rows: &[super::super::slots::Row]) -> io::Result<()> {
    let mut envelope: Option<crate::package::revocation::timeline::Bounds> = None;
    for row in rows {
        let bounds = repair::capture_bounds(row.source_t_us.ok_or_else(invalid)?,row.source_uncertainty_us)?;
        envelope = Some(match envelope { None => bounds, Some(old) => crate::package::revocation::timeline::Bounds {
            earliest: old.earliest.min(bounds.earliest), latest: old.latest.max(bounds.latest) } });
    }
    write_json(&root.join("DEPENDENCY.json"),&Dependency { generation,epoch,capture: envelope.ok_or_else(invalid)?, through: None })?;
    let name = identity(monitor,segment);
    let epoch_links = owner.0.root.join("epoch-video").join(epoch.0.to_string()); fs::create_dir_all(&epoch_links)?;
    mark(&epoch_links.join(&name))?;
    for row in rows {
        #[cfg(feature = "dev-log")]
        let _link_timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::RegisterFrameLink, [monitor.0 as u64, epoch.0, segment.0 as u64]);
        owner.check()?;
        let id = row.frame_id.ok_or_else(invalid)?;
        let links = frame_links(owner,id).join("video"); fs::create_dir_all(&links)?;
        let before = owner.capture_revision(); mark(&links.join(&name))?;
        // Descriptor first, then link, then tombstone/revision recheck closes
        // both possible orderings with the independent PNG withdrawal writer.
        if owner.image_withdrawn(id)? || owner.capture_revision() != before && owner.image_withdrawn(id)? {
            dirty(owner,&name,true)?;
        }
    }
    dirty(owner,&name,false)
}
fn bundle(owner: &Handle, monitor: MonitorId, original: SegmentId) -> PathBuf {
    owner.0.root.join("bundles").join(format!("{}-{}", monitor.0, original.0))
}
fn media(root: &Path, monitor: MonitorId, segment: SegmentId) -> PathBuf {
    root.join(ArtifactKind::VideoSegment { monitor, segment }.relative_uri())
}
fn frames(root: &Path) -> PathBuf { root.join(ArtifactKind::Journal(StreamId::Frames).relative_uri()) }
impl Handle {
    pub fn register_video(&self, summary: &SegmentSummary, index: &[super::super::slots::Row], grace: i64) -> Result<(), super::super::ProbeError> {
        crate::platform::windows::trace_result!(VideoRegister, [summary.monitor.0 as u64, 0, summary.segment.0 as u64], {
        if index.iter().all(|row| row.capture_source == Some(SelectedSourceKind::Elevated)) { return Ok(()); }
        self.check().map_err(|error| self.failure(error))?;
        let epoch = summary.encoding.as_ref().ok_or_else(invalid).map_err(|error| self.failure(error))?.admission_epoch;
        if index.is_empty() || index.len() as u64 != summary.frame_count
            || index.iter().any(|row| !row.encoded || row.capture_source != Some(SelectedSourceKind::Ordinary)
                || row.admission_epoch != epoch) { return Err(self.failure(invalid())); }
        let transfer = crate::platform::windows::trace_result!(RegisterReserve, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { self.reserve(false) }).map_err(|error| self.failure(error))?;
        let prepared = (|| -> io::Result<bool> {
            let generation = transfer.generation;
            let root = bundle(self, summary.monitor, summary.segment);
            let version = root.join("0");
            fs::create_dir_all(version.join(ArtifactKind::video_dir(summary.monitor)))?;
            let mut writer = Writer::create(&frames(&version))?;
            crate::platform::windows::trace_result!(RegisterRows, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], {
            for (sequence, row) in index.iter().enumerate() {
                self.check()?;
                let mut value = serde_json::to_value(row).map_err(io::Error::other)?;
                value["seq"] = Value::from(sequence as u64 + 1);
                value["recv_t_us"] = Value::from(row.receipt.0);
                value["decision_grace_us"] = Value::from(grace.unsigned_abs());
                writer.row(&value)?;
            }
            Ok::<(), io::Error>(())
            })?;
            crate::platform::windows::trace_result!(RegisterRowsFinish, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { writer.finish(&|| self.check()) })?;
            let video = MonitorVideo { monitor: summary.monitor, fps: summary.encoding.as_ref().ok_or_else(invalid)?.fps,
                degraded: summary.encoding.as_ref().ok_or_else(invalid)?.software, slots: index.len() as u64,
                encoded: index.len() as u64, repaired_samples: None, approval_suppressed: 0, unavailable: false,
                counters: Default::default(), segments: vec![summary.clone()], intervals_without_video: 0,
                short_intervals_without_video: 0, open_interval: None };
            // The verifier already released/flushed this file. Ready is published
            // only after it has moved and CURRENT plus all sidecars are durable.
            crate::platform::windows::trace_result!(RegisterMediaMove, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { fs::rename(media(self.root(), summary.monitor, summary.segment), media(&version, summary.monitor, summary.segment)) })?;
            crate::platform::windows::trace_result!(RegisterCurrent, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { write_json(&root.join("CURRENT.json"), &Current { version: 0, fence: None, video }) })?;
            crate::platform::windows::trace_result!(RegisterDependencies, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { publish_dependencies(self,&root,summary.monitor,summary.segment,generation,epoch,index) })?;
            // process reads READY before its generation filter, so publish the
            // complete descriptor atomically even while its generation is future.
            crate::platform::windows::trace_result!(RegisterReady, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { self.publish_registration(&root.join("READY.json"), &Ready { generation, epoch }) })?;
            crate::platform::windows::trace_result!(RegisterDescriptor, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { write_json(&self.0.root.join("registrations").join(format!("{generation}.json")),
                &Registered::Bundle { monitor: summary.monitor, segment: summary.segment }) })?;
            Ok(true)
        })();
        crate::platform::windows::trace_result!(RegisterCommit, [summary.monitor.0 as u64, epoch.0, summary.segment.0 as u64], { transfer.finish(prepared) })?;
        Ok(())
    
        })
    }
    pub fn failure(&self, error: io::Error) -> super::super::ProbeError {
        let error = super::super::io_error("Maintain live correction ownership", error);
        self.0.worker.report_fault(crate::session::fault::FaultReport::attempt(
            &error.to_error(crate::package::diagnostics::FailureComponent::Video)));
        error
    }
}

#[derive(Serialize,Deserialize)]
struct Proof { version: u64, decision: u64, index_revision: u64, fence: Option<SessionTimeUs>, epoch_end: Option<SessionTimeUs> }
fn save_proof(owner: &Handle, root: &Path, current: &Current, epoch: AdmissionEpoch, identity: Option<(u64,u64)>) -> io::Result<()> {
    if let Some((decision,index_revision)) = identity {
        replace_json(&root.join("PROOF.json"),&Proof { version: current.version,decision,index_revision,
            fence: current.fence,epoch_end: owner.read_epoch(epoch)?.end },&|| owner.check())?;
    }
    Ok(())
}
fn candidate(name: &str) -> io::Result<(&str,bool)> {
    let (identity,reason) = name.rsplit_once('-').ok_or_else(invalid)?; parse_identity(identity)?;
    match reason { "h" => Ok((identity,false)), "w" => Ok((identity,true)), _ => Err(invalid()) }
}
fn move_to_dirty(owner: &Handle, path: &Path, name: &str) -> io::Result<()> {
    candidate(name)?; mark(&owner.0.root.join("dirty-video").join(name))?; fs::remove_file(path)
}
pub(super) fn dirty_pending(owner: &Handle) -> io::Result<bool> {
    Ok(fs::read_dir(owner.0.root.join("dirty-video"))?.next().transpose()?.is_some())
}
pub(super) fn finish_pass(owner: &Handle, current: bool) -> io::Result<()> {
    for entry in fs::read_dir(owner.0.root.join("work-video"))? {
        owner.check()?; let entry=entry?; let name=entry.file_name().into_string().map_err(|_| invalid())?; candidate(&name)?;
        if current { fs::remove_file(entry.path())?; } else { move_to_dirty(owner,&entry.path(),&name)?; }
    }
    Ok(())
}
pub(super) fn drained(owner: &Handle) -> io::Result<bool> {
    for directory in ["dirty-video","work-video","pending-video"] {
        if fs::read_dir(owner.0.root.join(directory))?.next().transpose()?.is_some() { return Ok(false); }
    }
    Ok(true)
}
#[derive(Default)]
pub(super) struct Progress {
    wait: WaitFor, generation: u64, history: u64,
    #[cfg(test)] pub pending_rows: u64,
}
#[derive(Serialize,Deserialize)]
struct PendingCandidate { wait: WaitFor, registration: u64, history: u64 }
pub(super) fn process(owner: &Handle, snapshot: &Snapshot, generation: u64, progress: &mut Progress) -> io::Result<WaitFor> {
    let adopted = snapshot.prepare_history()?;
    if adopted.pending() { return Ok(adopted); }
    let mut waiting = progress.wait;
    let history = owner.history_revision();
    // New bundle arrivals do not reread unrelated time-pending metadata.
    if waiting.reached(Some(snapshot.fence))
        || waiting.epoch_registration && progress.generation != generation
        || waiting.history && progress.history != history {
    waiting = WaitFor::default();
    for entry in fs::read_dir(owner.0.root.join("pending-video"))? {
        owner.check()?; let entry=entry?; let name=entry.file_name().into_string().map_err(|_| invalid())?;
        #[cfg(test)] { progress.pending_rows += 1; }
        candidate(&name)?;
        let pending: PendingCandidate = read_json(&entry.path())?;
        if pending.wait.reached(Some(snapshot.fence))
            || pending.wait.epoch_registration && pending.registration != generation
            || pending.wait.history && pending.history != owner.history_revision() {
            move_to_dirty(owner,&entry.path(),&name)?;
        } else { waiting.merge(pending.wait); }
    }
    }
    progress.generation = generation;
    progress.history = history;
    let mut pending_removed = false;
    for entry in fs::read_dir(owner.0.root.join("dirty-video"))? {
        owner.check()?; let entry=entry?; let name=entry.file_name().into_string().map_err(|_| invalid())?;
        let (identity,withdrawal) = candidate(&name)?; let (monitor,segment)=parse_identity(identity)?;
        let root=bundle(owner,monitor,segment);
        let claim=owner.0.root.join("work-video").join(&name);
        if claim.try_exists()? { continue; }
        fs::rename(entry.path(),&claim)?;
        let old_pending=owner.0.root.join("pending-video").join(&name);
        if old_pending.try_exists()? { fs::remove_file(old_pending)?; pending_removed = true; }
        let dependency: Dependency = read_json(&root.join("DEPENDENCY.json"))?;
        let history_before = owner.history_revision();
        let pending = if dependency.generation > generation { WaitFor::epoch() } else {
            let ready: Ready = read_json(&root.join("READY.json"))?;
            if ready.generation != dependency.generation || ready.epoch != dependency.epoch { return Err(invalid()); }
            process_one(owner,snapshot,&root,ready,withdrawal)?
        };
        if pending.pending() {
            waiting.merge(pending);
            let path=owner.0.root.join("pending-video").join(&name);
            write_json(&path,&PendingCandidate { wait: pending,registration:generation,history:history_before })?;
            fs::remove_file(&claim)?;
        }
        // Successful claims remain until run reobserves its entire producer
        // tuple. A recreated producer name is never cleared by this claim.
    }
    if pending_removed {
        waiting = WaitFor::default();
        for entry in fs::read_dir(owner.0.root.join("pending-video"))? {
            owner.check()?;
            #[cfg(test)] { progress.pending_rows += 1; }
            let entry=entry?; let pending: PendingCandidate=read_json(&entry.path())?; waiting.merge(pending.wait);
        }
    }
    progress.wait = waiting;
    Ok(waiting)
}
fn process_one(owner: &Handle, snapshot: &Snapshot, root: &Path, ready: Ready, withdrawal: bool) -> io::Result<WaitFor> {
        let mut current: Current = read_json(&root.join("CURRENT.json"))?;
        let source = root.join(current.version.to_string());
        let identity = owner.0.history.proof_identity(ready.epoch.0,None)?;
        let proof_path = root.join("PROOF.json");
        if !withdrawal && proof_path.try_exists()? {
            let proof: Proof = read_json(&proof_path)?;
            if proof.version == current.version && Some(proof.decision) == identity.map(|identity| identity.0)
                && proof.fence == current.fence && proof.epoch_end == owner.read_epoch(ready.epoch)?.end { return Ok(WaitFor::default()); }
        }
        let epoch = owner.read_epoch(ready.epoch)?;
        let needed = match current.fence {
            Some(fence) => fence,
            None => repair::required_fence(&source, &current.video, &|| owner.check())?,
        };
        let mut dependency: Dependency = read_json(&root.join("DEPENDENCY.json"))?;
        if dependency.through.is_none() {
            dependency.through = Some(needed);
            replace_json(&root.join("DEPENDENCY.json"),&dependency,&|| owner.check())?;
        }
        let pending = WaitFor::time(needed, snapshot.fence, epoch.end);
        if pending.pending() {
            return Ok(pending);
        }
        let fence = current.fence.unwrap_or(snapshot.fence).min(snapshot.fence);
        let next = current.version.checked_add(1).ok_or_else(invalid)?;
        let stage = root.join(next.to_string());
        // A leftover version is an unfinished transaction, not permission to
        // overwrite or reuse an outcome whose commit status is unknown.
        fs::create_dir(&stage)?;
        fs::create_dir_all(stage.join("raw/video"))?;
        fs::create_dir(stage.join("work"))?;
        let mut history = match snapshot.history(owner, ready.epoch, fence, None)? {
            cache::Lookup::Ready(history) => history.into_history(),
            cache::Lookup::Pending(wait) => { fs::remove_dir_all(&stage)?; return Ok(wait); },
        };
        let proof_identity = owner.0.history.proof_identity(ready.epoch.0,Some(history.revision()))?;
        if !withdrawal && proof_path.try_exists()? {
            let proof: Proof = read_json(&proof_path)?;
            if proof.version == current.version && Some(proof.decision) == proof_identity.map(|identity| identity.0)
                && proof.fence == current.fence && proof.epoch_end == epoch.end {
                drop(history); fs::remove_dir_all(&stage)?;
                save_proof(owner,&root,&current,ready.epoch,proof_identity)?;
                return Ok(WaitFor::default());
            }
        }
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
            save_proof(owner,&root,&current,ready.epoch,proof_identity)?;
            return Ok(WaitFor::default());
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
        save_proof(owner,&root,&next,ready.epoch,proof_identity)?;
        crate::devlog::devlog!("approval_repair", "action=live_committed monitor={} bundle={} version={} samples={}",
            next.video.monitor.0, root.display(), next.version, next.video.repaired_samples.unwrap_or(next.video.encoded));
    Ok(WaitFor::default())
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
                if name != "READY.json" && name != "CURRENT.json" && name != "DEPENDENCY.json" && name != "PROOF.json" && name != current.version.to_string() { return Err(invalid()); }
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
