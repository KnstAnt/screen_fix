//! Attempt-local history construction on the calling correction owner. The
//! short control mutex owns bounded descriptors/reservations, never disk IO.
use super::*;
use std::{collections::VecDeque, sync::Weak};
use crate::package::revocation::{index::{ArtifactLease, Validated}, journal::incremental::{self, Authority, Store}};

const RESIDENT: usize = 32;
const LIVE_VIEWS: usize = 34;
struct PrivateFile { path: PathBuf, blocks: bool, retired: AtomicBool, deferred: Arc<AtomicBool> }
impl PrivateFile {
    fn new(path: PathBuf, blocks: bool, deferred: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self { path, blocks, retired: AtomicBool::new(false), deferred })
    }
}
impl Drop for PrivateFile {
    fn drop(&mut self) {
        if self.retired.load(Ordering::Acquire) && !self.deferred.load(Ordering::Acquire) {
            let _ = fs::remove_file(&self.path);
            if self.blocks { let _ = fs::remove_file(self.path.with_extension("blocks")); }
        }
        // Mandatory final workspace cleanup still accounts for every remnant.
    }
}
struct RootView { transaction: u64, revision: u64, clock: ClockOrigin, authority: Authority, directory: PathBuf,
    footprints: Option<Arc<PrivateFile>>, domains: Option<Arc<PrivateFile>>, heads: Option<Arc<PrivateFile>> }
struct LeaseEntry { directory: PathBuf, lease: Weak<ArtifactLease> }
#[derive(Default)]
struct State {
    builder: Option<Builder>, reserved: bool, failed: bool, waiters: bool,
    hits: u64, misses: u64,
    root: Option<Arc<RootView>>, resident: VecDeque<Arc<Validated>>, leases: Vec<LeaseEntry>,
}
struct Builder { store: Store, counts: Counts }
#[derive(Default)]
pub(super) struct Control {
    state: Mutex<State>, revision: AtomicU64, deferred: Arc<AtomicBool>,
    #[cfg(test)] dispatch_panic: AtomicBool,
    #[cfg(test)] before_reserve: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)] dispatch_gate: Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
    #[cfg(test)] build_gate: Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
}
impl Control {
    pub(super) fn report_operations(&self) {
        #[cfg(feature = "dev-log")]
        {
            let report = {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.builder.as_ref().map(|builder| (builder.store.operations(),
                    [builder.counts.registrations, builder.counts.domain_rows_copied,
                     builder.counts.footprint_candidates, builder.counts.global_loss,
                     builder.counts.global_unknown, builder.counts.index_builds,
                     state.hits, state.misses,
                     builder.counts.heads.sort_read, builder.counts.heads.old_read,
                     builder.counts.heads.delta_read, builder.counts.heads.output]))
            };
            if let Some((source, counts)) = report {
                // Formatting and logging are outside the observer mutex.
                crate::devlog::devlog!("approval_repair", "action=history_operations source={source:?} registrations={} domain_rows_copied={} footprint_candidates={} global_loss={} global_unknown={} indexes={} cache_hits={} cache_misses={} head_sort_read={} head_old_read={} head_delta_read={} head_output={}",
                    counts[0],counts[1],counts[2],counts[3],counts[4],counts[5],counts[6],counts[7],counts[8],counts[9],counts[10],counts[11]);
            }
        }
    }
    pub(super) fn revision(&self) -> u64 { self.revision.load(Ordering::Acquire) }
    fn reserve<'a>(&'a self, owner: &Handle) -> io::Result<Option<Reservation<'a>>> {
        #[cfg(feature = "dev-log")]
        let _timing = crate::platform::windows::video_diagnostics::owner_span(crate::platform::windows::video_diagnostics::Stage::HistoryMutex, [0; 3]);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(feature = "dev-log")] drop(_timing);
        if state.failed { return Err(invalid()); }
        if state.reserved {
        #[cfg(feature = "dev-log")]
        crate::platform::windows::video_diagnostics::owner_record(crate::platform::windows::video_diagnostics::Stage::HistoryBusy, std::time::Duration::ZERO, [0; 3]);
 state.waiters = true; return Ok(None); }
        if self.revision().checked_add(1).is_none()
            || state.builder.as_ref().is_some_and(|builder| builder.counts.intermediate_metadata.checked_add(9).is_none()) { return Err(invalid()); }
        state.reserved = true;
        let builder = state.builder.take();
        let previous = state.root.clone();
        drop(state);
        Ok(Some(Reservation { control: self, owner: owner.clone(), builder, previous,
            index: None, retire: Vec::new(), authorities: Vec::with_capacity(3), transactions: Vec::with_capacity(3), finished: false }))
    }
    fn publish(&self, owner: &Handle) {
        if self.revision.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1)).is_err() {
            self.state.lock().unwrap_or_else(PoisonError::into_inner).failed = true;
            let _ = owner.failure(invalid());
        }
        // Revision precedes wake. A wake is never a proof grant.
        owner.0.worker.pipeline_notify().publish(super::super::pipeline::Event::Policy);
        owner.wake();
    }
}
fn authority_metadata(authority: &Authority) -> impl Iterator<Item = (String, bool)> + '_ {
    authority.footprints.as_ref().map(|(path, _)| (path.clone(), true)).into_iter()
        .chain(authority.domains.as_ref().map(|path| (path.clone(), false)))
        .chain(authority.heads.as_ref().map(|(path, _)| (path.clone(), false)))
}
fn obsolete_metadata(authorities: &[Authority], previous: Option<&Authority>, current: Option<&Authority>) -> Vec<(String, bool)> {
    let mut obsolete = Vec::with_capacity(9);
    for authority in authorities {
        for candidate in authority_metadata(authority) {
            if previous.into_iter().chain(current).flat_map(authority_metadata).any(|keep| keep.0 == candidate.0)
                || obsolete.iter().any(|old: &(String,bool)| old.0 == candidate.0) { continue; }
            obsolete.push(candidate);
        }
    }
    obsolete
}
struct Reservation<'a> { control: &'a Control, owner: Handle, builder: Option<Builder>, previous: Option<Arc<RootView>>,
    index: Option<Arc<Validated>>, retire: Vec<PathBuf>, authorities: Vec<Authority>, transactions: Vec<u64>, finished: bool }
impl Reservation<'_> {
    fn finish(mut self, failed: bool) -> io::Result<()> {
        crate::platform::windows::trace_result!(HistoryAdopt, [0; 3], {
        let mut files = Vec::new();
        let next = self.builder.as_ref().map(|builder| {
            let authority = builder.store.authority().clone();
            let mut select = |relative: Option<&str>, old: Option<&Arc<PrivateFile>>, blocks: bool| {
                let selected = relative.map(|relative| builder.store.directory().join(relative));
                if selected.as_ref() == old.map(|old| &old.path) { return old.cloned(); }
                if let Some(old) = old { files.push(old.clone()); }
                selected.map(|path| PrivateFile::new(path, blocks, self.control.deferred.clone()))
            };
            let footprints = select(authority.footprints.as_ref().map(|(path, _)| path.as_str()),
                self.previous.as_ref().and_then(|old| old.footprints.as_ref()), true);
            let domains = select(authority.domains.as_deref(), self.previous.as_ref().and_then(|old| old.domains.as_ref()), false);
            let heads = select(authority.heads.as_ref().map(|(path, _)| path.as_str()), self.previous.as_ref().and_then(|old| old.heads.as_ref()), false);
            Arc::new(RootView { transaction: builder.store.transaction(), revision: builder.store.revision(), clock: builder.store.clock(), authority,
                directory: builder.store.directory().to_owned(), footprints, domains, heads })
        });
        let intermediate = obsolete_metadata(&self.authorities,
            self.previous.as_ref().map(|root| &root.authority), next.as_ref().map(|root| &root.authority));
        if let Some(builder) = self.builder.as_mut() {
            builder.counts.intermediate_metadata = builder.counts.intermediate_metadata.checked_add(intermediate.len() as u64)
                .expect("reservation prechecked at most nine metadata retirements");
        }
        let metadata_root = next.as_ref().map(|root| root.directory.clone());
        let (old, notify, evicted, retired, unpinned) = {
            let mut state = self.control.state.lock().unwrap_or_else(PoisonError::into_inner);
            let changed = state.root.as_ref().map(|root| root.transaction) != next.as_ref().map(|root| root.transaction);
            let old = std::mem::replace(&mut state.root, next);
            state.builder = self.builder.take(); state.reserved = true; state.failed |= failed;
            state.leases.retain(|entry| entry.lease.strong_count() != 0);
            let mut retired = Vec::new(); let mut unpinned = Vec::new();
            for path in &self.retire {
                match state.leases.iter().find(|entry| &entry.directory == path).and_then(|entry| entry.lease.upgrade()) {
                    Some(lease) => retired.push(lease), None => unpinned.push(path.clone()),
                }
            }
            let mut evicted = Vec::new();
            let length = state.resident.len();
            for _ in 0..length {
                if let Some(index) = state.resident.pop_front() {
                    if self.retire.iter().any(|path| path == index.directory())
                        || self.index.as_ref().is_some_and(|new| new.path() == index.path()) { evicted.push(index); }
                    else { state.resident.push_back(index); }
                }
            }
            if let Some(index) = self.index.take() {
                let lease = index.lease();
                if !state.leases.iter().any(|entry| entry.directory == index.directory()) {
                    state.leases.push(LeaseEntry { directory: index.directory().to_owned(), lease: Arc::downgrade(&lease) });
                }
                // The new index itself pins this temporary lease, so this
                // clone cannot perform filesystem cleanup while locked.
                drop(lease);
                state.resident.push_back(index);
            }
            while state.resident.len() > RESIDENT { if let Some(index) = state.resident.pop_front() { evicted.push(index); } }
            if state.leases.len() > RESIDENT + LIVE_VIEWS { state.failed = true; }
            let notify = changed || failed || state.waiters; state.waiters = false;
            (old, notify, evicted, retired, unpinned)
        };
        for file in files { file.retired.store(true, Ordering::Release); }
        for lease in retired { lease.retire(); }
        drop(old); drop(evicted);
        if !self.control.deferred.load(Ordering::Acquire) {
            for path in unpinned { let _ = fs::remove_dir_all(path); }
            if let Some(root) = metadata_root {
                for (relative, blocks) in intermediate {
                    if let Ok(path) = private_path(&root, &relative) {
                        let _ = fs::remove_file(&path);
                        if blocks { let _ = fs::remove_file(path.with_extension("blocks")); }
                    }
                }
            }
        }
        #[cfg(test)]
        if self.control.dispatch_panic.swap(false,Ordering::AcqRel) { panic!("fixture unwind after public root adoption"); }
        #[cfg(test)]
        {
            let gate=self.control.dispatch_gate.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some((entered,resume))=gate { let _=entered.send(()); let _=resume.recv(); }
        }
        // Candidate dispatch follows public RootView adoption. A consumer
        // cannot consume a new dirty name using the preceding clean head.
        let dispatched = (|| {
            let mut seen = Vec::with_capacity(3);
            for transaction in &self.transactions {
                if *transaction == 0 || seen.contains(transaction) { continue; } seen.push(*transaction);
                let root = self.owner.0.root.join("history-cache");
                let deltas=root.join("transactions").join(transaction.to_string()).join("head-deltas");
                if !deltas.try_exists()? { continue; }
                for entry in fs::read_dir(deltas)? {
                    let entry=entry?; let head:Head=read_small(&entry.path())?;
                    if head.mode == Mode::Dirty || head.mode == Mode::Exact && head.impact.is_some() {
                        super::bundles::dirty_epoch(&self.owner.0.root,head.epoch,head.impact)?;
                        super::images::dirty_epoch(&self.owner.0.root,head.epoch,head.impact)?;
                    }
                }
            }
            Ok(())
        })();
        let dispatched = dispatched.map_err(|error| super::super::repair::video_error(self.owner.failure(error)));
        if dispatched.is_err() { self.control.state.lock().unwrap_or_else(PoisonError::into_inner).failed=true; }
        let release_waiters = {
            let mut state=self.control.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.reserved=false; let waiting=state.waiters;state.waiters=false;waiting
        };
        if notify || release_waiters || dispatched.is_err() { self.control.publish(&self.owner); }
        self.finished=true;
        dispatched
    
        })
    }

}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = self.control.state.lock().unwrap_or_else(PoisonError::into_inner);
            // finish may already have returned the committed builder before
            // dispatch unwound. Preserve that durable owner and its root.
            if let Some(builder)=self.builder.take() { state.builder=Some(builder); }
            state.reserved = false; state.failed = true;
            drop(state);
            let _ = self.owner.failure(technical_error(io::ErrorKind::Other, "History construction ended without releasing its reservation"));
            self.control.publish(&self.owner);
        }
    }
}

use crate::package::revocation::{domains::{self, LiveEditor}, journal::incremental::PreparedInfo,
    timeline::{Bounds, Scope}};
use crate::protocol::ClockOrigin;
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode { Dirty, PositiveOnly, Exact }
#[derive(Clone, Serialize, Deserialize)]
struct Artifact { directory: String, path: String, revision: u64, attempt_revision: u64, admission_revision: u64 }
#[derive(Clone, Serialize, Deserialize)]
struct Head {
    epoch: u64, domain: Option<Domain>, mode: Mode, artifact: Option<Artifact>,
    prepared: Option<PreparedInfo>, decision: u64, impact: Option<SessionTimeUs>, evidence: u64,
}
impl Head {
    fn empty(epoch: u64) -> Self { Self { epoch, domain: None, mode: Mode::Dirty, artifact: None,
        prepared: None, decision: 0, impact: None, evidence: 0 } }
}
fn record_decision(head: &mut Head, equal: bool) -> io::Result<()> {
    if !equal { head.decision = head.decision.checked_add(1).ok_or_else(invalid)?; }
    if equal { head.impact = None; }
    Ok(())
}
fn read_small<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > 128 * 1024 { return Err(invalid()); }
    serde_json::from_reader(file).map_err(io::Error::other)
}
fn relative(root: &Path, path: &Path) -> io::Result<String> {
    Ok(path.strip_prefix(root).map_err(|_| invalid())?.to_str().ok_or_else(invalid)?.replace('\\', "/"))
}
fn private_path(root: &Path, relative: &str) -> io::Result<PathBuf> {
    if relative.len() > 512 || Path::new(relative).is_absolute()
        || Path::new(relative).components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return Err(invalid()); }
    Ok(root.join(relative))
}
fn staged_head(root: &Path, stage: &Path, old: u64, epoch: u64,
    mutate: impl FnOnce(&mut Head) -> io::Result<()>) -> io::Result<()> {
    if epoch == 0 { return Err(invalid()); }
    let directory = stage.join("head-deltas"); fs::create_dir_all(&directory)?;
    let path = directory.join(epoch.to_string());
    let mut head: Head = if path.try_exists()? { read_small(&path)? }
        else { incremental::epoch_state(root, epoch, old)?.unwrap_or_else(|| Head::empty(epoch)) };
    if head.epoch != epoch { return Err(invalid()); }
    mutate(&mut head)?;
    // This is private unpublished staging; one reserved builder owns it.
    let mut file = fs::File::create(path)?;
    use std::io::Write;
    serde_json::to_writer(&mut file, &head).map_err(io::Error::other)?;
    file.write_all(b"\n")?; file.sync_all()
}
fn finish_heads(root: &Path, stage: &Path, transaction: u64, previous: Option<&(String,u64)>,
    check: &dyn Fn() -> io::Result<()>, operations: &mut incremental::HeadOperations) -> io::Result<Option<(String,u64)>> {
    use std::io::Write;
    let directory = stage.join("head-deltas");
    if !directory.try_exists()? { return Ok(previous.cloned()); }
    let delta = stage.join("head-references.jsonl");
    let mut references = std::io::BufWriter::new(fs::File::create_new(&delta)?);
    let mut count = 0_u64;
    for entry in fs::read_dir(directory)? {
        check()?; let entry = entry?;
        let epoch: u64 = entry.file_name().to_str().ok_or_else(invalid)?.parse().map_err(|_| invalid())?;
        let head: Head = read_small(&entry.path())?;
        if head.epoch != epoch { return Err(invalid()); }
        incremental::write_epoch_state(stage, transaction, epoch, &head)?;
        serde_json::to_writer(&mut references, &incremental::HeadReference { epoch, transaction }).map_err(io::Error::other)?;
        references.write_all(b"\n")?; count = count.checked_add(1).ok_or_else(invalid)?;
    }
    references.flush()?; references.get_ref().sync_all()?;
    Ok(Some(incremental::build_head_catalog(root,stage,transaction,previous,&delta,count,check,operations)?))
}

fn dirty(root: &Path, stage: &Path, old: u64, epoch: u64, at: SessionTimeUs, revision: u64) -> io::Result<()> {
    staged_head(root, stage, old, epoch, |head| {
        head.mode = Mode::Dirty; head.impact = Some(head.impact.map_or(at, |prior| prior.min(at)));
        head.evidence = revision; Ok(())
    })
}
#[derive(Default)]
struct Counts { registrations: u64, domain_rows_copied: u64, footprint_candidates: u64, global_loss: u64, global_unknown: u64,
    index_builds: u64, intermediate_metadata: u64, heads: incremental::HeadOperations }
impl Builder {
    fn synchronize(&mut self, owner: &Handle, generation: u64, check: &dyn Fn() -> io::Result<()>, counts: &mut Counts) -> io::Result<()> {
        crate::platform::windows::trace_result!(HistorySync, [0; 3], {
        if generation < self.store.authority().registration { return Ok(()); }
        if generation == self.store.authority().registration { return Ok(()); }
        let root = self.store.directory().to_owned(); let old = self.store.transaction();
        self.store.publish_authority(&mut |stage, transaction, _revision, authority| {
            let mut next = authority.clone();
            let mut editor: Option<LiveEditor> = None;
            let destination = stage.join("domains");
            for id in authority.registration.checked_add(1).ok_or_else(invalid)?..=generation {
                check()?;
                let update: Registered = read_small(&owner.0.root.join("registrations").join(format!("{id}.json")))?;
                counts.registrations = counts.registrations.checked_add(1).ok_or_else(invalid)?;
                if let Registered::Epoch { domain } = update {
                    if editor.is_none() {
                        let previous = authority.domains.as_ref().map(|path| private_path(&root, path)).transpose()?;
                        if let Some(path) = &previous {
                            let bytes = fs::metadata(path)?.len(); if bytes < 16 || (bytes-16) % 32 != 0 { return Err(invalid()); }
                            counts.domain_rows_copied = counts.domain_rows_copied.checked_add((bytes-16)/32).ok_or_else(invalid)?;
                        }
                        editor = Some(LiveEditor::create(previous.as_deref(), &destination)?);
                    }
                    let value = Domain { epoch: domain.epoch.0,
                        span: Span { start: domain.start, end: domain.end.unwrap_or(SessionTimeUs(i64::MAX)) }, source: domain.source };
                    editor.as_mut().ok_or_else(invalid)?.set(value)?;
                    staged_head(&root, stage, old, value.epoch, |head| {
                        if head.domain.is_some_and(|prior| prior.span.start != value.span.start || prior.source != value.source) { return Err(invalid()); }
                        head.domain = Some(value); head.mode=Mode::Dirty; head.impact=Some(SessionTimeUs(i64::MIN)); Ok(())
                    })?;
                }
            }
            if let Some(editor) = editor { editor.finish()?; next.domains = Some(relative(&root, &destination)?); }
            next.registration = generation;
            next.heads = finish_heads(&root, stage, transaction, authority.heads.as_ref(), check, &mut counts.heads)?;
            Ok(next)
        }, &|from, to| crate::platform::windows::trace_result!(HistoryPublish, [0; 3], { super::super::replace_manifest(from, to, check) }), check)
    
        })
    }
    fn ingest(&mut self, prefix: &crate::package::revocation::journal::Provisional<Raw>,
        check: &dyn Fn() -> io::Result<()>, counts: &mut Counts) -> io::Result<()> {
        crate::platform::windows::trace_result!(HistoryIngest, [0; 3], {
        let root = self.store.directory().to_owned(); let old = self.store.transaction(); let old_revision = self.store.revision();
        self.store.advance_with(prefix, &mut |stage, transaction, revision, authority| {
            let mut received = old_revision;
            incremental::for_changes(stage, check, |change| {
                received = received.checked_add(1).ok_or_else(invalid)?;
                if change.observation.evidence.revision != received { return Err(invalid()); }
                match change.observation.evidence.scope {
                    Scope::Admission(epoch) if change.stable => staged_head(&root, stage, old, epoch, |head| {
                        if head.mode == Mode::Exact { head.mode = Mode::PositiveOnly; }
                        head.evidence = received; Ok(())
                    })?,
                    Scope::Admission(epoch) => dirty(&root, stage, old, epoch, SessionTimeUs(i64::MIN), received)?,
                    Scope::Attempt => {
                        let mut impact = change.observation.evidence.bounds.earliest;
                        let scanned = incremental::footprint_hits(&root, authority, old_revision, impact, check, |epoch, bound| {
                            impact = impact.min(bound); dirty(&root, stage, old, epoch, bound, received)
                        })?;
                        counts.footprint_candidates = counts.footprint_candidates.checked_add(scanned).ok_or_else(invalid)?;
                        match change.global {
                            Some(incremental::GlobalReason::EventLoss) => counts.global_loss = counts.global_loss.checked_add(1).ok_or_else(invalid)?,
                            Some(incremental::GlobalReason::UnknownSourceTime) => counts.global_unknown = counts.global_unknown.checked_add(1).ok_or_else(invalid)?,
                            None => {},
                        }
                        if let Some(path) = &authority.domains {
                            domains::live_affected(&private_path(&root, path)?, impact, check, |domain|
                                dirty(&root, stage, old, domain.epoch, impact, received))?;
                        }
                    }
                }
                Ok(())
            })?;
            if received != revision { return Err(invalid()); }
            let mut next = authority.clone();
            next.heads = finish_heads(&root, stage, transaction, authority.heads.as_ref(), check, &mut counts.heads)?;
            Ok(next)
        }, &|from, to| crate::platform::windows::trace_result!(HistoryPublish, [0; 3], { super::super::replace_manifest(from, to, check) }), check)
    
        })
    }
}

pub(super) enum Lookup { Ready(History), Pending(WaitFor) }
pub(super) enum Resolution { Ready(History), Pending(WaitFor), RefreshSnapshot, Adopted }
#[cfg(test)]
impl Lookup { pub(super) fn ready(self) -> Option<History> { match self { Self::Ready(history) => Some(history), Self::Pending(_) => None } } }
impl Control {
    fn resident(&self, path: &Path) -> io::Result<Option<Arc<Validated>>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.failed { return Err(invalid()); }
        if let Some(position) = state.resident.iter().position(|index| index.path() == path) {
            state.hits = state.hits.checked_add(1).ok_or_else(invalid)?;
            let index = state.resident.remove(position).ok_or_else(invalid)?;
            state.resident.push_back(index.clone());
            Ok(Some(index))
        } else { state.misses = state.misses.checked_add(1).ok_or_else(invalid)?; Ok(None) }
    }
    fn lease(&self, directory: &Path) -> Arc<ArtifactLease> {
        let lease = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.leases.iter().find(|entry| entry.directory == directory).and_then(|entry| entry.lease.upgrade())
        };
        lease.unwrap_or_else(|| ArtifactLease::new_deferred(directory, self.deferred.clone()))
    }
    fn open(&self, root: &Path, epoch: u64, artifact: &Artifact, check: &dyn Fn() -> io::Result<()>) -> io::Result<Arc<Validated>> {
        let path = private_path(root, &artifact.path)?;
        if let Some(index) = self.resident(&path)? {
            if index.revision() != artifact.revision { return Err(invalid()); }
            return Ok(index);
        }
        let directory = private_path(root, &artifact.directory)?;
        // Called only by the reserved builder for an evicted head. Head
        // replacement cannot race this full validation; hits need no gate.
        Validated::reopen_with_lease(&path, artifact.revision, epoch, self.lease(&directory), check)
    }
    pub(super) fn proof_identity(&self, epoch: u64, revision: Option<u64>) -> io::Result<Option<(u64,u64)>> {
        let root = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.failed { return Err(invalid()); } state.root.clone()
        };
        let Some(root) = root else { return Ok(None); };
        let Some(head) = incremental::epoch_state::<Head>(&root.directory,epoch,root.transaction)? else { return Ok(None); };
        if head.mode == Mode::Dirty { return Ok(None); }
        let Some(artifact) = head.artifact else { return Ok(None); };
        if revision.is_some_and(|revision| artifact.revision != revision) { return Ok(None); }
        Ok(Some((head.decision,artifact.revision)))
    }
    pub(super) fn history(&self, owner: &Handle, prefix: &crate::package::revocation::journal::Provisional<Raw>,
        generation: u64, number: u64, clock: ClockOrigin, domain: Domain, positive: Option<Bounds>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Resolution> {
        self.history_inner(owner,prefix,generation,number,clock,Some(domain),positive,check)
    }
    pub(super) fn prepare(&self, owner: &Handle, prefix: &crate::package::revocation::journal::Provisional<Raw>,
        generation: u64, number: u64, clock: ClockOrigin, check: &dyn Fn() -> io::Result<()>) -> io::Result<Resolution> {
        self.history_inner(owner,prefix,generation,number,clock,None,None,check)
    }
    fn history_inner(&self, owner: &Handle, prefix: &crate::package::revocation::journal::Provisional<Raw>,
        generation: u64, number: u64, clock: ClockOrigin, domain: Option<Domain>, positive: Option<Bounds>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Resolution> {
        crate::platform::windows::trace_result!(HistoryLookup, [0; 3], {
        check()?;
        if owner.0.evidence.failed() { return Err(invalid()); }
        let root = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.failed { return Err(invalid()); }
            // Public RootView adoption is followed by bounded committed impact
            // dispatch. Closure/adoption must wait for its real release wake.
            if domain.is_none() && state.reserved { state.waiters=true; return Ok(Resolution::Pending(WaitFor::history())); }
            state.root.clone()
        };
        if let Some(root) = root {
            if root.directory != owner.0.root.join("history-cache") || root.clock != clock { return Err(invalid()); }
            if root.revision > prefix.revision() || root.authority.registration > generation {
                return Ok(Resolution::RefreshSnapshot);
            }
            if root.revision == prefix.revision() && root.authority.registration >= generation {
                let Some(domain) = domain else { return Ok(Resolution::Adopted); };
                if let Some(head) = incremental::epoch_state::<Head>(&root.directory, domain.epoch, root.transaction)? {
                    if head.epoch != domain.epoch || head.mode != Mode::Dirty && head.domain.is_none() || head.domain.is_some_and(|known| known.span.start != domain.span.start || known.source != domain.source) { return Err(invalid()); }
                    if head.mode != Mode::Dirty && (head.mode == Mode::Exact || positive.is_some())
                        && let Some(artifact) = &head.artifact
                        && let Some(index) = self.resident(&private_path(&root.directory, &artifact.path)?)? {
                        if index.revision() != artifact.revision { return Err(invalid()); }
                        let current = {
                            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                            !state.failed && state.root.as_ref().is_some_and(|current| current.transaction == root.transaction)
                        };
                        if !current { return Ok(Resolution::RefreshSnapshot); }
                        let mut history = History::shared(domain, index, check)?;
                        if head.mode == Mode::Exact || history.permits_capture(domain.epoch, domain.source, positive.ok_or_else(invalid)?, check)? {
                            return Ok(Resolution::Ready(history));
                        }
                    }
                }
            }
        }
        #[cfg(test)]
        {
            let hook = self.before_reserve.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(hook) = hook { hook(); }
        }
        let Some(mut reserved) = self.reserve(owner)? else { return Ok(Resolution::Pending(WaitFor::history())); };
        #[cfg(test)]
        {
            let gate = self.build_gate.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some((entered, resume)) = gate { let _ = entered.send(()); let _ = resume.recv(); }
        }
        let mut authorities = Vec::with_capacity(3);
        let mut transactions = Vec::with_capacity(3);
        let result = (|| {
            #[cfg(test)]
            if let Some(error) = FAILURE_INPUT.with(|slot| slot.borrow_mut().take()) { return Err(error); }
            if reserved.builder.is_none() {
                check()?;
                let store = Store::create(&owner.0.root.join("history-cache"), clock)
                    .map_err(|error| if error.kind() == io::ErrorKind::Interrupted { io::Error::other(error) } else { error })?;
                reserved.builder = Some(Builder { store, counts: Counts::default() });
            }
            let builder = reserved.builder.as_mut().ok_or_else(invalid)?;
            if builder.store.clock() != clock { return Err(invalid()); }
            if builder.store.revision() > prefix.revision() || builder.store.authority().registration > generation {
                return Ok((Resolution::RefreshSnapshot, None, None));
            }
            let mut counts = std::mem::take(&mut builder.counts);
            let build = (|| {
                let before=builder.store.transaction();
                let result = builder.synchronize(owner, generation, check, &mut counts);
                authorities.push(builder.store.authority().clone());
                if builder.store.transaction()!=before { transactions.push(builder.store.transaction()); } result?;
                let before=builder.store.transaction();
                let result = builder.ingest(prefix, check, &mut counts);
                authorities.push(builder.store.authority().clone());
                if builder.store.transaction()!=before { transactions.push(builder.store.transaction()); } result?;
                let before=builder.store.transaction();
                let result = match domain {
                    Some(domain) => builder.prove(self, domain, positive, number, check, &mut counts),
                    None => Ok((Resolution::Adopted,None,None)),
                };
                authorities.push(builder.store.authority().clone());
                if builder.store.transaction()!=before { transactions.push(builder.store.transaction()); } result
            })();
            builder.counts = counts;
            build
        })();
        reserved.authorities = authorities; reserved.transactions=transactions;
        let failed = result.as_ref().is_err_and(|error| error.kind() != io::ErrorKind::Interrupted);
        if result.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::Interrupted) {
            self.deferred.store(true, Ordering::Release);
        }
        let response = match result {
            Ok((lookup, index, retired)) => { reserved.index = index; if let Some(retired) = retired { reserved.retire.push(retired); } Ok(lookup) },
            Err(error) if failed => {
                // Consume/report the owned original before failure publication
                // can wake another observer. The existing typed I/O bridge
                // retains that CaptureError cause for outer I/O callers.
                let reported = owner.failure(error);
                #[cfg(test)]
                FAILURE_REPORTED.with(|slot| { if let Some(hook) = slot.borrow_mut().take() { hook(); } });
                Err(super::super::repair::video_error(reported))
            },
            Err(error) => Err(error),
        };
        reserved.finish(failed)?;
        response
    
        })
    }
}
impl Builder {
    fn prove(&mut self, control: &Control, domain: Domain, positive: Option<Bounds>, number: u64,
        check: &dyn Fn() -> io::Result<()>, counts: &mut Counts)
        -> io::Result<(Resolution, Option<Arc<Validated>>, Option<PathBuf>)> {
        crate::platform::windows::trace_result!(HistoryProve, [0, domain.epoch, number], {
        let root = self.store.directory().to_owned();
        let Some(catalog) = self.store.authority().domains.as_ref() else { return Ok((Resolution::Pending(WaitFor::epoch()), None, None)); };
        let Some(registered) = domains::live_find(&private_path(&root, catalog)?, domain.epoch)? else { return Ok((Resolution::Pending(WaitFor::epoch()), None, None)); };
        if registered.span.start != domain.span.start || registered.source != domain.source || domain.span.end > registered.span.end { return Err(invalid()); }
        let mut head: Head = incremental::epoch_state(&root, domain.epoch, self.store.transaction())?.unwrap_or_else(|| Head::empty(domain.epoch));
        let old = head.artifact.as_ref().map(|artifact| control.open(&root, domain.epoch, artifact, check)).transpose()?;
        if head.mode == Mode::Exact || head.mode == Mode::PositiveOnly && positive.is_some() {
            if let Some(index) = &old {
                let mut history = History::shared(domain, index.clone(), check)?;
                if head.mode == Mode::Exact || history.permits_capture(domain.epoch, domain.source, positive.ok_or_else(invalid)?, check)? {
                    return Ok((Resolution::Ready(history), Some(index.clone()), None));
                }
            }
        }
        let work = root.join("work").join(format!("{number}-{}", domain.epoch));
        let previous = head.prepared.as_ref().map(|info| self.store.load_prepared(info)).transpose()?;
        let prepared = crate::platform::windows::trace_result!(HistoryIndex, [0, domain.epoch, number], { self.store.prepare_epoch(domain.epoch, previous.as_ref(), &work, check) })?
            .or(previous).ok_or_else(invalid)?;
        let artifact_directory = root.join("indices").join(format!("{number}-{}", domain.epoch));
        fs::create_dir(&artifact_directory)?;
        let path = artifact_directory.join("allowed.idx");
        let canonical = Span::new(domain.span.start, SessionTimeUs(i64::MAX)).ok_or_else(invalid)?;
        let index = prepared.ordered.build_index_checked(domain.epoch, canonical, &path, check)?
            .validated_with_lease(&path, control.lease(&artifact_directory));
        counts.index_builds = counts.index_builds.checked_add(1).ok_or_else(invalid)?;
        let equal = if let Some(old) = &old {
            let mut before = History::shared(Domain { span: canonical, ..registered }, old.clone(), check)?;
            let mut after = History::shared(Domain { span: canonical, ..registered }, index.clone(), check)?;
            before.same_decisions(&mut after, check)?
        } else { false };
        let retired = head.artifact.as_ref().map(|artifact| private_path(&root, &artifact.directory)).transpose()?;
        let old_work = head.prepared.as_ref().map(|info| self.store.load_prepared(info)).transpose()?.map(|prepared| prepared.directory);
        let footprint_directory = root.join("work").join(format!("footprints-{number}-{}", domain.epoch));
        let footprints = crate::platform::windows::trace_result!(HistoryFootprint, [0, domain.epoch, number], { self.store.replace_footprints(&prepared, &footprint_directory, check) })?;
        let attempt_revision = self.store.partition_revision(Scope::Attempt)?.1;
        let admission_revision = self.store.partition_revision(Scope::Admission(domain.epoch))?.1;
        head.mode = Mode::Exact; head.domain = Some(registered);
        head.artifact = Some(Artifact { directory: relative(&root, &artifact_directory)?, path: relative(&root, &path)?,
            revision: prepared.revision, attempt_revision, admission_revision });
        head.prepared = Some(prepared.info()); head.evidence = self.store.revision();
        record_decision(&mut head, equal)?;
        let transaction = self.store.transaction();
        let mut discarded = None;
        self.store.publish_authority(&mut |stage, next, _, authority| {
            let mut authority = authority.clone(); authority.footprints = Some(footprints.clone());
            authority.replay.retain(|epoch| *epoch != domain.epoch); authority.replay.push(domain.epoch);
            if authority.replay.len() > 3 {
                let epoch = authority.replay.remove(0);
                staged_head(&root, stage, transaction, epoch, |old| {
                    discarded = old.prepared.take(); Ok(())
                })?;
            }
            staged_head(&root, stage, transaction, domain.epoch, |current| { *current = head.clone(); Ok(()) })?;
            authority.heads = finish_heads(&root, stage, next, authority.heads.as_ref(), check, &mut counts.heads)?; Ok(authority)
        }, &|from, to| crate::platform::windows::trace_result!(HistoryPublish, [0; 3], { super::super::replace_manifest(from, to, check) }), check)?;
        // All large metadata cleanup runs on the reserved owner, never under
        // the observer lock; Stop transfers it to final workspace removal.
        if !control.deferred.load(Ordering::Acquire) {
            if let Some(old) = old_work && old != prepared.directory { check()?; fs::remove_dir_all(old)?; }
            if let Some(discarded) = discarded {
                let discarded = self.store.load_prepared(&discarded)?;
                check()?; fs::remove_dir_all(discarded.directory)?;
                let states = root.join("epochs").join(discarded.epoch.to_string());
                if states.try_exists()? { check()?; fs::remove_dir_all(states)?; }
            }
        }
        Ok((Resolution::Ready(History::shared(domain, index.clone(), check)?), Some(index), retired))
    
        })
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Metrics {
    pub normalized: u64, pub indexes: u64, pub resident: usize, pub leases: usize,
}
#[cfg(test)]
impl Control {
    pub(super) fn operation_counts(&self) -> incremental::Operations {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.builder.as_ref().expect("fixture observes a released builder").store.operations()
    }
    pub(super) fn metrics(&self) -> Metrics {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let builder = state.builder.as_ref().expect("fixture observes a released builder");
        Metrics { normalized: builder.store.operations().normalized, indexes: builder.counts.index_builds,
            resident: state.resident.len(), leases: state.leases.len() }
    }
    pub(super) fn fixture_gate(&self, entered: std::sync::mpsc::SyncSender<()>, resume: std::sync::mpsc::Receiver<()>) {
        *self.build_gate.lock().unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }
    pub(super) fn fixture_evict(&self) {
        let entries = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.resident.drain(..).collect::<Vec<_>>()
        };
        drop(entries);
    }
}

#[cfg(test)]
thread_local! {
    static FAILURE_INPUT: std::cell::RefCell<Option<io::Error>> = std::cell::RefCell::new(None);
    static FAILURE_REPORTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}
#[cfg(test)]
pub(super) fn fixture_failure(error: io::Error, reported: impl FnOnce() + 'static) {
    FAILURE_INPUT.with(|slot| *slot.borrow_mut() = Some(error));
    FAILURE_REPORTED.with(|slot| *slot.borrow_mut() = Some(Box::new(reported)));
}

#[cfg(test)]
#[test]
fn full_decision_change_is_independent_of_a_positive_only_reuse_certificate() {
    let mut head = Head::empty(1);
    head.mode = Mode::PositiveOnly; head.decision = 7; head.impact = Some(SessionTimeUs(20));
    record_decision(&mut head, false).unwrap();
    assert_eq!(head.decision, 8);
    assert_eq!(head.impact, Some(SessionTimeUs(20)));
    record_decision(&mut head, true).unwrap();
    assert_eq!(head.decision, 8); assert_eq!(head.impact, None);
}

#[cfg(test)]
impl Control {
    pub(super) fn fixture_pin_root(&self) -> impl FnOnce() {
        let root = self.state.lock().unwrap_or_else(PoisonError::into_inner).root.clone().unwrap();
        move || drop(root)
    }
}

#[cfg(test)]
impl Control {
    pub(super) fn fixture_dispatch_gate(&self, entered: std::sync::mpsc::SyncSender<()>, resume: std::sync::mpsc::Receiver<()>) {
        *self.dispatch_gate.lock().unwrap_or_else(PoisonError::into_inner)=Some((entered,resume));
    }
}

#[cfg(test)]
impl Control {
    pub(super) fn fixture_unwind_after_adoption(&self) { self.dispatch_panic.store(true,Ordering::Release); }
    pub(super) fn fixture_failure_state(&self) -> (bool,bool,bool) {
        let state=self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (state.failed,state.reserved,state.builder.is_some())
    }
}

#[cfg(test)]
impl Control {
    pub(super) fn fixture_before_reserve(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_reserve.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }
}
