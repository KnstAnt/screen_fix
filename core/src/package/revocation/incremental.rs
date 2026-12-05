//! Private accepted-prefix derivation. The native journal remains authority.
//! Only the existing correction builder mutates this store; published indexes
//! have separate immutable descriptors and independent reader cursors.
use super::*;
use std::io::{Seek, SeekFrom};
use serde::{Deserialize, Serialize};
use crate::protocol::ClockOrigin;
use super::super::{raw::Raw, reconcile, timeline::Scope};

const LEVELS: usize = 16;
const RUNS: usize = 15 * LEVELS;
const MANIFEST_BYTES: u64 = 128 * 1024;
const BLOCK_HEADER: u64 = 24;
const BLOCK_BYTES: u64 = 40;
const BLOCK_MAGIC: &[u8; 8] = b"SFKEY001";
type Key = (SessionTimeUs, SessionTimeUs, u64);
fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "Invalid incremental accepted history") }
fn source_key(item: &Observation) -> Key {
    (item.evidence.bounds.earliest, item.evidence.bounds.latest, item.evidence.revision)
}
fn partition(scope: Scope) -> io::Result<String> {
    match scope { Scope::Attempt => Ok("attempt".into()), Scope::Admission(epoch) if epoch != 0 => Ok(format!("epoch-{epoch}")), _ => Err(invalid()) }
}
fn valid_partition_name(name: &str) -> bool {
    name == "attempt" || name.strip_prefix("epoch-").is_some_and(|epoch|
        epoch.parse::<u64>().ok().is_some_and(|epoch| epoch != 0 && name == format!("epoch-{epoch}")))
}
fn json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = File::open(path)?;
    if file.metadata()?.len() > MANIFEST_BYTES { return Err(invalid()); }
    serde_json::from_reader(file).map_err(io::Error::other)
}
fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
    file.write_all(b"\n")?; file.sync_all()
}

#[derive(Clone, Serialize, Deserialize)]
struct Run { file: String, level: usize, count: u64 }
#[derive(Clone, Default, Serialize, Deserialize)]
struct Partition { count: u64, newest: u64, runs: Vec<Run> }
impl Partition {
    fn validate(&self) -> io::Result<()> {
        if self.runs.len() > RUNS { return Err(invalid()); }
        let mut levels = [0; LEVELS];
        let mut count = 0_u64;
        for run in &self.runs {
            if run.level >= LEVELS || run.count == 0 || run.file.len() > 512
                || Path::new(&run.file).is_absolute() || Path::new(&run.file).components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return Err(invalid()); }
            levels[run.level] += 1;
            if levels[run.level] >= MERGE_FAN_IN { return Err(invalid()); }
            count = count.checked_add(run.count).ok_or_else(invalid)?;
        }
        if count != self.count || (count == 0) != (self.newest == 0) { return Err(invalid()); }
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
struct VersionRollback { partition: String, bytes: u64, #[serde(default)] head: bool }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Authority {
    pub(crate) footprints: Option<(String, u64)>, pub(crate) domains: Option<String>,
    pub(crate) registration: u64, pub(crate) replay: Vec<u64>,
    #[serde(default)] pub(crate) heads: Option<(String, u64)>,
}
impl Authority {
    fn validate(&self) -> io::Result<()> {
        if self.replay.len() > 3 || self.replay.iter().any(|epoch| *epoch == 0) { return Err(invalid()); }
        for path in self.footprints.as_ref().map(|(path, _)| path).into_iter().chain(self.domains.as_ref()).chain(self.heads.as_ref().map(|(path, _)| path)) {
            if path.len() > 512 || Path::new(path).is_absolute()
                || Path::new(path).components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return Err(invalid()); }
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum GlobalReason { UnknownSourceTime, EventLoss }
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Change {
    pub(crate) observation: Observation, pub(crate) stable: bool,
    #[serde(default)] pub(crate) global: Option<GlobalReason>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Root {
    transaction: u64, revision: u64, raw_offset: u64, normalized_offset: u64,
    clock: ClockOrigin, last: Option<Raw>, #[serde(default)] authority: Authority,
}
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct Operations {
    #[cfg(test)]
    pub normalization_us: u64,
    #[cfg(test)]
    pub delta_file_opens: u64,
    pub normalized: u64, pub source_sorted: u64, pub source_merged: u64, pub source_read: u64, pub replayed: u64,
    pub resolved_sorted: u64, pub resolved_merged: u64,
    /// Parsed input rows, including those discarded by rollback/filtering.
    pub normalized_discovery_read: u64, pub old_resolved_read: u64,
    pub resolved_merge_inputs: u64, pub old_dependency_read: u64,
    pub footprint_history_read: u64, pub footprint_merge_inputs: u64,
}
/// A cursor never resumes after uncertain IO. The caller reports the original
/// cause; subsequent lookups fail closed rather than adopting partial files.
pub(crate) struct Store {
    directory: PathBuf, root: Root, failed: Arc<AtomicBool>, source: Option<PathBuf>,
    source_failed: Option<Arc<AtomicBool>>, next_state: u64, next_transaction: u64,
    active: Option<(u64, PathBuf)>, abandoned: Option<PathBuf>, publication_started: bool,
    operations: Operations,
}
impl Store {
    pub(crate) fn create(directory: &Path, clock: ClockOrigin) -> io::Result<Self> {
        fs::create_dir(directory)?;
        for name in ["partitions", "transactions", "epochs", "heads", "work", "indices"] { fs::create_dir(directory.join(name))?; }
        File::create_new(directory.join("normalized.jsonl"))?.sync_all()?;
        let root = Root { transaction: 0, revision: 0, raw_offset: 0, normalized_offset: 0, clock, last: None, authority: Authority::default() };
        write_json(&directory.join("ROOT.json"), &root)?;
        Ok(Self { directory: directory.to_owned(), root, failed: Arc::new(AtomicBool::new(false)), source: None, source_failed: None, next_state: 0, next_transaction: 0, active: None, abandoned: None, publication_started: false, operations: Operations::default() })
    }
    pub(crate) fn revision(&self) -> u64 { self.root.revision }
    #[cfg(any(test, feature = "dev-log"))]
    pub(crate) fn operations(&self) -> Operations { self.operations }
    fn check(&self) -> io::Result<()> {
        if self.failed.load(Ordering::Acquire) || self.source_failed.as_ref().is_some_and(|failed| failed.load(Ordering::Acquire)) { Err(invalid()) } else { Ok(()) }
    }
    /// Existing write-through replacement is supplied by the platform owner;
    /// no new filesystem publication implementation is introduced here.
    #[cfg(test)]
    pub(crate) fn advance(&mut self, prefix: &Provisional<Raw>,
        publish: &dyn Fn(&Path, &Path) -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        self.advance_with(prefix, &mut |_, _, _, authority| Ok(authority.clone()), publish, check)
    }
    pub(crate) fn directory(&self) -> &Path { &self.directory }
    pub(crate) fn transaction(&self) -> u64 { self.root.transaction }
    pub(crate) fn authority(&self) -> &Authority { &self.root.authority }
    pub(crate) fn clock(&self) -> ClockOrigin { self.root.clock }
    pub(crate) fn partition_revision(&self, scope: Scope) -> io::Result<(u64, u64)> {
        let state = self.partition(&partition(scope)?)?; Ok((state.count, state.newest))
    }
    /// Prepare actual dirty/positive-only epoch states before the SAME root T
    /// acknowledges newer evidence. Callers must not independently publish heads.
    pub(crate) fn advance_with(&mut self, prefix: &Provisional<Raw>,
        prepare: &mut dyn FnMut(&Path, u64, u64, &Authority) -> io::Result<Authority>,
        publish: &dyn Fn(&Path, &Path) -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        self.check()?;
        match &self.source {
            Some(path) if path != &prefix.records.path => { self.failed.store(true, Ordering::Release); return Err(invalid()); },
            None => { self.source = Some(prefix.records.path.clone()); self.source_failed = Some(prefix.records.failed.clone()); },
            _ => {},
        }
        self.publication_started = false;
        let result = self.advance_inner(prefix, prepare, publish, check);
        self.complete(result)
    }
    fn complete(&mut self, result: io::Result<()>) -> io::Result<()> {
        if let Err(error) = &result {
            let committed = self.active.as_ref().is_some_and(|(transaction, _)| self.root.transaction == *transaction);
            if error.kind() == io::ErrorKind::Interrupted && (!self.publication_started || committed) {
                // No authoritative raw state is changed. The PNG owner can
                // hand off promptly; private rollback IO belongs to the next
                // builder, not to the stop-sensitive producer's error path.
                if !committed && let Some((_, directory)) = &self.active { self.abandoned = Some(directory.clone()); }
            } else {
                self.failed.store(true, Ordering::Release);
                self.active = None;
                // An uncertain publication must not be swallowed by the PNG
                // Stop-sensitive Interrupted => Stopped handling.
                return result.map_err(|error| if error.kind() == io::ErrorKind::Interrupted { io::Error::other(error) } else { error });
            }
        }
        self.active = None;
        result
    }
    fn advance_inner(&mut self, prefix: &Provisional<Raw>,
        prepare: &mut dyn FnMut(&Path, u64, u64, &Authority) -> io::Result<Authority>, publish: &dyn Fn(&Path, &Path) -> io::Result<()>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        check()?; prefix.records.check()?;
        self.clean_abandoned(check)?;
        let revision = prefix.records.revision;
        if revision < self.root.revision { return Err(invalid()); }
        if revision == self.root.revision { return Ok(()); }
        self.next_transaction = self.next_transaction.checked_add(1).ok_or_else(invalid)?;
        let transaction = self.next_transaction;
        let stage = self.directory.join("transactions").join(transaction.to_string());
        fs::create_dir(&stage)?;
        self.active = Some((transaction, stage.clone()));
        let delta = stage.join("delta"); fs::create_dir(&delta)?;
        let mut retired = File::create_new(stage.join("retired"))?;
        let mut versions_before = File::create_new(stage.join("versions-before"))?;
        #[cfg(test)]
        let normalization_started = std::time::Instant::now();
        let mut changes = BufWriter::new(File::create_new(stage.join("changes.jsonl"))?);
        let mut input = Records::<Raw>::open_checked(&prefix.records.path, check)?;
        input.reader.seek(SeekFrom::Start(self.root.raw_offset))?;
        let normalized = File::options().append(true).open(self.directory.join("normalized.jsonl"))?;
        if normalized.metadata()?.len() != self.root.normalized_offset { return Err(invalid()); }
        let mut normalized = BufWriter::new(normalized);
        // Bounded to one partition writer, independent of history/epoch count.
        let mut delta_writer: Option<(String, BufWriter<File>)> = None;
        let mut next = self.root.clone(); next.transaction = transaction;
        while next.revision < revision {
            check()?;
            let raw = input.next();
            input.check()?;
            let raw = raw.ok_or_else(invalid)?;
            let expected = next.revision.checked_add(1).ok_or_else(invalid)?;
            if raw.envelope.revision != expected || !raw.valid_original() { return Err(invalid()); }
            let item = raw.normalize(self.root.clock).ok_or_else(invalid)?;
            let name = partition(item.evidence.scope)?;
            if delta_writer.as_ref().is_none_or(|(current, _)| current != &name) {
                if let Some((_, mut writer)) = delta_writer.take() { writer.flush()?; }
                #[cfg(test)]
                { self.operations.delta_file_opens += 1; }
                delta_writer = Some((name.clone(), BufWriter::new(File::options().create(true).append(true).open(delta.join(&name))?)));
            }
            write_row(&mut delta_writer.as_mut().expect("partition writer opened").1, &item)?;
            write_row(&mut normalized, &item)?;
            write_row(&mut changes, &Change { observation: item, stable: stable_read(next.last, raw), global: match raw.source {
                super::super::raw::Source::Loss { .. } => Some(GlobalReason::EventLoss),
                super::super::raw::Source::Transition { bounds: None, .. } => Some(GlobalReason::UnknownSourceTime),
                _ => None,
            } })?;
            next.last = Some(raw); next.revision = expected;
            self.operations.normalized = self.operations.normalized.checked_add(1).ok_or_else(invalid)?;
        }
        input.check()?; next.raw_offset = input.reader.stream_position()?;
        if let Some((_, mut writer)) = delta_writer.take() { writer.flush()?; }
        normalized.flush()?; normalized.get_ref().sync_all()?;
        next.normalized_offset = normalized.get_ref().metadata()?.len(); drop(normalized);
        changes.flush()?;
        #[cfg(test)]
        { self.operations.normalization_us = self.operations.normalization_us.saturating_add(
            u64::try_from(normalization_started.elapsed().as_micros()).unwrap_or(u64::MAX)); }
        // Partition names on disk replace an attempt-sized resident changed set.
        let mut added = 0_u64;
        for entry in fs::read_dir(&delta)? {
            check()?;
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| invalid())?;
            let path = entry.path();
            File::options().write(true).open(&path)?.sync_all()?;
            let mut reader = Records::<Observation>::open_checked(&path, check)?;
            let mut count = 0_u64;
            let mut newest = 0;
            for item in reader.by_ref() {
                if partition(item.evidence.scope)? != name { return Err(invalid()); }
                count = count.checked_add(1).ok_or_else(invalid)?;
                newest = newest.max(item.evidence.revision);
            }
            reader.check()?;
            added = added.checked_add(count).ok_or_else(invalid)?;
            let directory = stage.join(&name); fs::create_dir(&directory)?;
            let sorted = sort::<Observation>(&path, &directory, "source", false, Validation::Projection { seal: revision, count }, check)?;
            self.operations.source_sorted = self.operations.source_sorted.checked_add(count).ok_or_else(invalid)?;
            build_blocks(&sorted, count, check)?;
            let mut state = self.partition(&name)?;
            state.count = state.count.checked_add(count).ok_or_else(invalid)?;
            state.newest = newest;
            state.runs.push(Run { file: relative(&self.directory, &sorted)?, level: 0, count });
            for level in 0..LEVELS {
                let selected = state.runs.iter().filter(|run| run.level == level).cloned().collect::<Vec<_>>();
                if selected.len() < MERGE_FAN_IN as usize { break; }
                if selected.len() != MERGE_FAN_IN as usize || level + 1 == LEVELS { return Err(invalid()); }
                let output = directory.join(format!("merged-{level}.jsonl"));
                let paths = selected.iter().map(|run| self.directory.join(&run.file)).collect::<Vec<_>>();
                let count = merge_paths::<Observation>(&paths, &output, false, check)?;
                let expected = selected.iter().try_fold(0_u64, |n, run| n.checked_add(run.count).ok_or_else(invalid))?;
                if count != expected { return Err(invalid()); }
                self.operations.source_merged = self.operations.source_merged.checked_add(count).ok_or_else(invalid)?;
                build_blocks(&output, count, check)?;
                for path in &paths {
                    writeln!(&mut retired, "{}", relative(&self.directory, path)?)?;
                    writeln!(&mut retired, "{}", relative(&self.directory, &path.with_extension("blocks"))?)?;
                }
                state.runs.retain(|run| run.level != level);
                state.runs.push(Run { file: relative(&self.directory, &output)?, level: level + 1, count });
            }
            state.validate()?;
            let versions = self.directory.join("partitions").join(&name);
            fs::create_dir_all(&versions)?;
            write_json(&versions.join(format!("{transaction}.json")), &state)?;
            let mut index = File::options().create(true).append(true).open(versions.join("versions"))?;
            let bytes = index.metadata()?.len(); if bytes % 16 != 0 { return Err(invalid()); }
            write_row(&mut versions_before, &VersionRollback { partition: name, bytes, head: false })?;
            versions_before.sync_all()?;
            index.write_all(&transaction.to_le_bytes())?; index.write_all(&state.count.to_le_bytes())?; index.sync_all()?;
        }
        if added != revision.checked_sub(self.root.revision).ok_or_else(invalid)? { return Err(invalid()); }
        check()?; prefix.records.check()?;
        retired.sync_all()?; drop(retired); versions_before.sync_all()?; drop(versions_before);
        changes.get_ref().sync_all()?; drop(changes);
        next.authority = prepare(&stage, transaction, next.revision, &self.root.authority)?;
        next.authority.validate()?;
        check()?; prefix.records.check()?;
        self.publish_candidate(&stage, next, publish, check)?;
        // Construction readers have all closed; immutable permission views do
        // not reference source-run files. Reclaim only replaced run versions.
        for path in BufReader::new(File::open(stage.join("retired"))?).lines() {
            check()?; fs::remove_file(self.directory.join(path?))?;
        }
        fs::remove_dir_all(delta)?;
        Ok(())
    }
    fn publish_candidate(&mut self, stage: &Path, next: Root, publish: &dyn Fn(&Path, &Path) -> io::Result<()>,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        let pending = stage.join("ROOT.pending"); write_json(&pending, &next)?;
        write_json(&stage.join("ROOT.version"), &next)?;
        check()?; self.check()?;
        self.publication_started = true;
        if let Err(error) = publish(&pending, &self.directory.join("ROOT.json")) {
            // A callback reporting failure after the atomic move is never an
            // abort. Retain the actual committed identity when it is readable;
            // the failure still latches and the original cause still wins.
            if let Ok(actual) = json::<Root>(&self.directory.join("ROOT.json"))
                && let (Ok(actual), Ok(expected)) = (serde_json::to_vec(&actual), serde_json::to_vec(&next))
                && actual == expected { self.root = next; }
            return Err(if error.kind() == io::ErrorKind::Interrupted { io::Error::other(error) } else { error });
        }
        // No fallible state transition follows durable root publication.
        self.root = next;
        Ok(())
    }
    pub(crate) fn publish_authority(&mut self,
        prepare: &mut dyn FnMut(&Path, u64, u64, &Authority) -> io::Result<Authority>,
        publish: &dyn Fn(&Path, &Path) -> io::Result<()>, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        self.check()?; self.publication_started = false;
        let result = (|| {
            self.clean_abandoned(check)?; check()?;
            self.next_transaction = self.next_transaction.checked_add(1).ok_or_else(invalid)?;
            let transaction = self.next_transaction;
            let stage = self.directory.join("transactions").join(transaction.to_string());
            fs::create_dir(&stage)?; self.active = Some((transaction, stage.clone()));
            File::create_new(stage.join("versions-before"))?.sync_all()?;
            let mut next = self.root.clone(); next.transaction = transaction;
            next.authority = prepare(&stage, transaction, next.revision, &self.root.authority)?;
            next.authority.validate()?;
            self.publish_candidate(&stage, next, publish, check)
        })();
        self.complete(result)
    }
    fn clean_abandoned(&mut self, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        let Some(directory) = self.abandoned.clone() else { return Ok(()); };
        check()?;
        let normalized = File::options().write(true).open(self.directory.join("normalized.jsonl"))?;
        if normalized.metadata()?.len() < self.root.normalized_offset { return Err(invalid()); }
        normalized.set_len(self.root.normalized_offset)?; normalized.sync_all()?;
        let rollback = directory.join("versions-before");
        if rollback.try_exists()? {
            let mut rows = BufReader::new(File::open(rollback)?);
            loop {
                check()?;
                let mut bytes = Vec::new();
                let size = (&mut rows).take(1025).read_until(b'\n', &mut bytes)?;
                if size == 0 { break; }
                if size > 1024 { return Err(invalid()); }
                // The ledger is flushed before the associated append starts.
                // An unfinished final ledger row has made no index mutation.
                if bytes.last() != Some(&b'\n') { break; }
                let prior: VersionRollback = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if prior.bytes % 16 != 0 || !valid_partition_name(&prior.partition) { return Err(invalid()); }
                let base = if prior.head {
                    if prior.partition == "attempt" { return Err(invalid()); }
                    self.directory.join("heads")
                } else { self.directory.join("partitions") };
                let versions = File::options().write(true).open(base.join(prior.partition).join("versions"))?;
                if versions.metadata()?.len() < prior.bytes { return Err(invalid()); }
                versions.set_len(prior.bytes)?; versions.sync_all()?;
            }
        }
        if !directory.try_exists()? { self.abandoned = None; return Ok(()); }
        check()?; fs::remove_dir_all(directory)?;
        self.abandoned = None;
        Ok(())
    }
    fn partition(&self, name: &str) -> io::Result<Partition> {
        self.check()?;
        let directory = self.directory.join("partitions").join(name);
        let mut index = match File::open(directory.join("versions")) {
            Ok(file) => file, Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Partition::default()), Err(e) => return Err(e),
        };
        let bytes = index.metadata()?.len(); if bytes % 16 != 0 { return Err(invalid()); }
        let (mut lo, mut hi) = (0, bytes / 16);
        while lo < hi {
            let mid = lo + (hi - lo) / 2; index.seek(SeekFrom::Start(mid * 16))?;
            let mut b = [0; 8]; index.read_exact(&mut b)?;
            if u64::from_le_bytes(b) <= self.root.transaction { lo = mid + 1; } else { hi = mid; }
        }
        if lo == 0 { return Ok(Partition::default()); }
        index.seek(SeekFrom::Start((lo - 1) * 16))?;
        let mut b = [0; 16]; index.read_exact(&mut b)?;
        let transaction = u64::from_le_bytes(b[..8].try_into().unwrap());
        let state: Partition = json(&directory.join(format!("{transaction}.json")))?;
        state.validate()?;
        if state.count != u64::from_le_bytes(b[8..].try_into().unwrap()) || state.newest > self.root.revision { return Err(invalid()); }
        Ok(state)
    }
    fn projection<'a>(&self, epoch: u64, after: Option<Key>, check: &'a dyn Fn() -> io::Result<()>) -> io::Result<Projection<'a>> {
        if epoch == 0 { return Err(invalid()); }
        let mut result = Projection { readers: Vec::new(), heads: Vec::new(), expected: 0, seen: 0, error: None, after, previous: None, read_count: 0 };
        for name in ["attempt".to_owned(), format!("epoch-{epoch}")] {
            let state = self.partition(&name)?;
            result.expected = result.expected.checked_add(state.count).ok_or_else(invalid)?;
            for run in state.runs {
                let path = self.directory.join(run.file);
                let mut reader = Records::<Observation>::open_checked(&path, check)?;
                if let Some(key) = after { reader.reader.seek(SeekFrom::Start(block_offset(&path, run.count, key)?))?; }
                let head = reader.next(); reader.check()?;
                if head.is_some() { result.read_count = result.read_count.checked_add(1).ok_or_else(invalid)?; }
                result.heads.push(head); result.readers.push(reader);
            }
        }
        if result.readers.len() > RUNS * 2 { return Err(invalid()); }
        Ok(result)
    }
}
fn relative(root: &Path, path: &Path) -> io::Result<String> {
    Ok(path.strip_prefix(root).map_err(|_| invalid())?.to_str().ok_or_else(invalid)?.replace('\\', "/"))
}

struct Projection<'a> {
    readers: Vec<Records<'a, Observation>>, heads: Vec<Option<Observation>>,
    expected: u64, seen: u64, error: Option<io::Error>, after: Option<Key>, previous: Option<Key>, read_count: u64,
}
impl Iterator for Projection<'_> {
    type Item = Observation;
    fn next(&mut self) -> Option<Observation> {
        if self.error.is_some() { return None; }
        loop {
            let index = self.heads.iter().enumerate().filter_map(|(i, item)| item.as_ref().map(|item| (i, source_key(item))))
                .min_by_key(|(_, key)| *key)?.0;
            let item = self.heads[index].take()?;
            self.heads[index] = self.readers[index].next();
            if self.heads[index].is_some() {
                match self.read_count.checked_add(1) { Some(n) => self.read_count = n, None => { self.error = Some(invalid()); return None; } }
            }
            if let Err(error) = self.readers[index].check() { self.error = Some(error); return None; }
            let key = source_key(&item);
            if self.previous.is_some_and(|previous| previous >= key) { self.error = Some(invalid()); return None; }
            self.previous = Some(key);
            if self.after.is_some_and(|after| key <= after) { continue; }
            match self.seen.checked_add(1) { Some(n) => self.seen = n, None => { self.error = Some(invalid()); return None; } }
            return Some(item);
        }
    }
}
impl Projection<'_> {
    fn check(&mut self, retained: u64) -> io::Result<()> {
        if let Some(error) = self.error.take() { return Err(error); }
        for reader in &mut self.readers { reader.check()?; }
        if retained.checked_add(self.seen) != Some(self.expected) { return Err(invalid()); }
        Ok(())
    }
}
fn build_blocks(path: &Path, expected: u64, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    build_blocks_for::<Observation>(path, expected, false, check)
}
fn ordered_key(item: &impl Record, by_end: bool) -> io::Result<Key> {
    let e = item.evidence();
    if e.settled_by.is_some() { return Err(invalid()); }
    Ok(if by_end { (e.bounds.latest, e.bounds.earliest, e.revision) }
        else { (e.bounds.earliest, e.bounds.latest, e.revision) })
}
fn build_blocks_for<T: Record>(path: &Path, expected: u64, by_end: bool,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    let mut reader = Records::<T>::open_checked(path, check)?;
    let mut file = File::create_new(path.with_extension("blocks"))?;
    file.write_all(&[0; BLOCK_HEADER as usize])?;
    let (mut count, mut blocks) = (0_u64, 0_u64);
    let mut previous = None;
    loop {
        let offset = reader.reader.stream_position()?;
        let Some(item) = reader.next() else { break; };
        let key = ordered_key(&item, by_end)?;
        if previous.is_some_and(|prior| prior >= key) { return Err(invalid()); } previous = Some(key);
        if count % CHUNK_RECORDS as u64 == 0 {
            for bytes in [key.0.0.to_le_bytes(), key.1.0.to_le_bytes(), key.2.to_le_bytes(), offset.to_le_bytes(),
                expected.saturating_sub(count).min(CHUNK_RECORDS as u64).to_le_bytes()] { file.write_all(&bytes)?; }
            blocks = blocks.checked_add(1).ok_or_else(invalid)?;
        }
        count = count.checked_add(1).ok_or_else(invalid)?;
    }
    reader.check()?; if count != expected { return Err(invalid()); }
    file.seek(SeekFrom::Start(0))?; file.write_all(if by_end { b"SFFOOT01" } else { BLOCK_MAGIC })?; file.write_all(&count.to_le_bytes())?; file.write_all(&blocks.to_le_bytes())?; file.sync_all()
}
fn block_offset(path: &Path, expected: u64, key: Key) -> io::Result<u64> {
    block_offset_order(path, expected, key, false)
}
fn block_offset_order(path: &Path, expected: u64, key: Key, by_end: bool) -> io::Result<u64> {
    let mut file = File::open(path.with_extension("blocks"))?;
    let mut header = [0; BLOCK_HEADER as usize]; file.read_exact(&mut header)?;
    let count = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let blocks = u64::from_le_bytes(header[16..].try_into().unwrap());
    if &header[..8] != (if by_end { b"SFFOOT01" } else { BLOCK_MAGIC }) || count != expected || blocks != count.div_ceil(CHUNK_RECORDS as u64)
        || blocks.checked_mul(BLOCK_BYTES).and_then(|n| n.checked_add(BLOCK_HEADER)) != Some(file.metadata()?.len()) { return Err(invalid()); }
    let mut read = |position: u64| -> io::Result<(Key, u64)> {
        file.seek(SeekFrom::Start(BLOCK_HEADER + position.checked_mul(BLOCK_BYTES).ok_or_else(invalid)?))?;
        let mut b = [0; BLOCK_BYTES as usize]; file.read_exact(&mut b)?;
        Ok(((SessionTimeUs(i64::from_le_bytes(b[..8].try_into().unwrap())), SessionTimeUs(i64::from_le_bytes(b[8..16].try_into().unwrap())),
            u64::from_le_bytes(b[16..24].try_into().unwrap())), u64::from_le_bytes(b[24..32].try_into().unwrap())))
    };
    let (mut lo, mut hi) = (0, blocks);
    while lo < hi { let mid = lo + (hi - lo) / 2; if read(mid)?.0 <= key { lo = mid + 1; } else { hi = mid; } }
    if lo == 0 { Ok(0) } else { Ok(read(lo - 1)?.1) }
}

const CHECKPOINT_MAGIC: &[u8; 8] = b"SFRECON1";
const CHECKPOINT_BYTES: u64 = 64;
#[derive(Clone, Copy, Default)]
struct Checkpoint { key: Option<Key>, inputs: u64, emitted: u64, state: u64 }
struct Checkpoints { file: File, count: u64 }
impl Checkpoints {
    fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?; let mut header = [0; 24]; file.read_exact(&mut header)?;
        let count = u64::from_le_bytes(header[8..16].try_into().unwrap());
        if &header[..8] != CHECKPOINT_MAGIC || header[16..] != [0; 8]
            || count.checked_mul(CHECKPOINT_BYTES).and_then(|n| n.checked_add(24)) != Some(file.metadata()?.len()) { return Err(invalid()); }
        Ok(Self { file, count })
    }
    fn at(&mut self, position: u64) -> io::Result<Checkpoint> {
        if position >= self.count { return Err(invalid()); }
        self.file.seek(SeekFrom::Start(24 + position.checked_mul(CHECKPOINT_BYTES).ok_or_else(invalid)?))?;
        let mut b = [0; CHECKPOINT_BYTES as usize]; self.file.read_exact(&mut b)?;
        let signed = |n| i64::from_le_bytes(b[n..n+8].try_into().unwrap());
        let number = |n| u64::from_le_bytes(b[n..n+8].try_into().unwrap());
        let key = (SessionTimeUs(signed(0)), SessionTimeUs(signed(8)), number(16));
        if key.0 > key.1 || key.2 == 0 || number(24) == 0 || number(40) == 0 || b[48..] != [0; 16] { return Err(invalid()); }
        Ok(Checkpoint { key: Some(key), inputs: number(24), emitted: number(32), state: number(40) })
    }
    fn before(&mut self, key: Key) -> io::Result<(u64, Checkpoint)> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi { let mid = lo + (hi-lo)/2; if self.at(mid)?.key.ok_or_else(invalid)? < key { lo = mid + 1; } else { hi = mid; } }
        Ok((lo, if lo == 0 { Checkpoint::default() } else { self.at(lo - 1)? }))
    }
}
fn checkpoint(file: &mut File, point: Checkpoint) -> io::Result<()> {
    let key = point.key.ok_or_else(invalid)?;
    for value in [key.0.0 as u64, key.1.0 as u64, key.2, point.inputs, point.emitted, point.state, 0, 0] { file.write_all(&value.to_le_bytes())?; }
    Ok(())
}
#[derive(Clone, Serialize, Deserialize)]
struct Resolved {
    #[serde(flatten)] evidence: Evidence,
    #[serde(rename = "_emission")] emission: u64,
    #[serde(rename = "_eof")] eof: bool,
}
impl Record for Resolved {
    fn evidence(&self) -> &Evidence { &self.evidence }
    fn evidence_mut(&mut self) -> &mut Evidence { &mut self.evidence }
}
#[derive(Serialize, Deserialize)]
struct Dependency { input: u64, eof: bool, inference: reconcile::Inference }
/// Prepared, not yet published by a permission/cache owner. Its source prefix
/// is exact. The eventual root transaction adopts head/footprints together.
pub(crate) struct Prepared {
    pub(crate) directory: PathBuf,
    pub(crate) epoch: u64,
    pub(crate) revision: u64,
    normalized_offset: u64,
    pub(crate) projected_count: u64,
    pub(crate) resolved_count: u64,
    pub(crate) ordered: Ordered,
}
fn reconcile_error(error: reconcile::Error<io::Error>) -> io::Error {
    match error { reconcile::Error::Output(error) => error,
        reconcile::Error::Invalid(reason) => technical_error(io::ErrorKind::InvalidData, match reason {
            reconcile::Invalid::Order => "Invalid incremental observations: Order",
            reconcile::Invalid::Scope => "Invalid incremental observations: Scope",
            reconcile::Invalid::Bounds => "Invalid incremental observations: Bounds",
            reconcile::Invalid::Revision => "Invalid incremental observations: Revision",
            reconcile::Invalid::Permission => "Invalid incremental observations: Permission",
            reconcile::Invalid::InconsistentSnapshots => "Invalid incremental observations: InconsistentSnapshots",
        }),
    }
}
impl Store {
    /// A caller must retain the previous prepared files until adoption/rejection
    /// finishes. None means the projection was unchanged, not an empty history.
    pub(crate) fn prepare_epoch(&mut self, epoch: u64, previous: Option<&Prepared>, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Prepared>> {
        self.check()?;
        let result = self.prepare_inner(epoch, previous, directory, check);
        if result.as_ref().is_err_and(|error| error.kind() != io::ErrorKind::Interrupted) {
            self.failed.store(true, Ordering::Release);
        }
        result
    }
    fn prepare_inner(&mut self, epoch: u64, previous: Option<&Prepared>, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Prepared>> {
        check()?;
        if epoch == 0 || previous.is_some_and(|p| p.epoch != epoch || p.revision > self.root.revision) { return Err(invalid()); }
        let minimum = self.minimum_change(epoch, previous, check)?;
        if previous.is_some() && minimum.is_none() { return Ok(None); }
        fs::create_dir(directory)?;
        let mut checkpoint_file = File::create_new(directory.join("checkpoints"))?;
        checkpoint_file.write_all(&[0; 24])?;
        let (mut checkpoints, point) = match (previous, minimum) {
            (Some(old), Some(key)) => {
                let mut old_points = Checkpoints::open(&old.directory.join("checkpoints"))?;
                let (count, point) = old_points.before(key)?;
                for position in 0..count { check()?; checkpoint(&mut checkpoint_file, old_points.at(position)?)?; }
                (count, point)
            },
            _ => (0, Checkpoint::default()),
        };
        let states = self.directory.join("epochs").join(epoch.to_string()).join("states");
        fs::create_dir_all(&states)?;
        let mut state = if point.state == 0 { reconcile::State::default() }
            else { read_state(&states.join(point.state.to_string()))? };
        if state.previous() != point.key { return Err(invalid()); }
        let mut projection = self.projection(epoch, point.key, check)?;
        let expected = projection.expected;
        let mut inputs = point.inputs;
        let mut emitted = point.emitted;
        let output = directory.join("suffix.jsonl");
        let mut writer = BufWriter::new(File::create_new(&output)?);
        let mut dependencies = BufWriter::new(File::create_new(directory.join("dependencies.jsonl"))?);
        if let Some(old) = previous {
            let mut rows = BufReader::new(File::open(old.directory.join("dependencies.jsonl"))?);
            while let Some(row) = read_dependency(&mut rows, check)? {
                self.operations.old_dependency_read = self.operations.old_dependency_read.checked_add(1).ok_or_else(invalid)?;
                if !row.eof && row.input <= point.inputs { write_row(&mut dependencies, &row)?; }
            }
        }
        for item in projection.by_ref() {
            check()?; inputs = inputs.checked_add(1).ok_or_else(invalid)?;
            if !item.evidence.scope.applies(epoch) { return Err(invalid()); }
            state.push_with_dependencies(epoch, self.root.revision, item, &mut |evidence| {
                emitted = emitted.checked_add(1).ok_or_else(invalid)?;
                write_row(&mut writer, &Resolved { evidence, emission: emitted, eof: false })
            }, &mut |inference| write_row(&mut dependencies, &Dependency { input: inputs, eof: false, inference })).map_err(reconcile_error)?;
            self.operations.replayed = self.operations.replayed.checked_add(1).ok_or_else(invalid)?;
            if inputs % CHUNK_RECORDS as u64 == 0 {
                self.next_state = self.next_state.checked_add(1).ok_or_else(invalid)?;
                write_state(&states.join(self.next_state.to_string()), &state)?;
                checkpoint(&mut checkpoint_file, Checkpoint { key: state.previous(), inputs, emitted, state: self.next_state })?;
                checkpoints = checkpoints.checked_add(1).ok_or_else(invalid)?;
            }
        }
        projection.check(point.inputs)?;
        self.operations.source_read = self.operations.source_read.checked_add(projection.read_count).ok_or_else(invalid)?;
        drop(projection);
        if inputs != expected { return Err(invalid()); }
        state.clone().finish_with_dependencies(|evidence| {
            emitted = emitted.checked_add(1).ok_or_else(invalid)?;
            write_row(&mut writer, &Resolved { evidence, emission: emitted, eof: true })
        }, |inference| write_row(&mut dependencies, &Dependency { input: inputs, eof: true, inference })).map_err(reconcile_error)?;
        writer.flush()?; writer.get_ref().sync_all()?; drop(writer);
        dependencies.flush()?; dependencies.get_ref().sync_all()?; drop(dependencies);
        checkpoint_file.seek(SeekFrom::Start(0))?; checkpoint_file.write_all(CHECKPOINT_MAGIC)?;
        checkpoint_file.write_all(&checkpoints.to_le_bytes())?; checkpoint_file.write_all(&0_u64.to_le_bytes())?;
        checkpoint_file.sync_all()?; drop(checkpoint_file);
        let count = emitted.checked_sub(point.emitted).ok_or_else(invalid)?;
        self.operations.resolved_sorted = self.operations.resolved_sorted.checked_add(count.checked_mul(2).ok_or_else(invalid)?).ok_or_else(invalid)?;
        let validation = Validation::Derived { seal: self.root.revision, count };
        let starts = sort::<Resolved>(&output, directory, "new-start", false, validation, check)?;
        let ends = sort::<Resolved>(&output, directory, "new-end", true, validation, check)?;
        let mut merged_count = count;
        let (starts, ends) = if let Some(old) = previous {
            let mut merge = |old_path: &Path, new_path: PathBuf, label: &str, by_end: bool| -> io::Result<PathBuf> {
                let retained = directory.join(format!("retained-{label}"));
                let mut reader = Records::<Resolved>::open_checked(old_path, check)?;
                let mut writer = BufWriter::new(File::create_new(&retained)?);
                let mut retained_count = 0_u64;
                for row in reader.by_ref() {
                    self.operations.old_resolved_read = self.operations.old_resolved_read.checked_add(1).ok_or_else(invalid)?;
                    if row.emission == 0 { return Err(invalid()); }
                    if !row.eof && row.emission <= point.emitted {
                        retained_count = retained_count.checked_add(1).ok_or_else(invalid)?;
                        write_row(&mut writer, &row)?;
                    }
                }
                reader.check()?;
                if retained_count != point.emitted { return Err(invalid()); }
                writer.flush()?; writer.get_ref().sync_all()?; drop(writer);
                let output = directory.join(format!("resolved-{label}"));
                merged_count = merge_paths_observed::<Resolved>(&[retained.clone(), new_path.clone()], &output, by_end, check, &mut || {
                    self.operations.resolved_merge_inputs = self.operations.resolved_merge_inputs.checked_add(1).ok_or_else(invalid)?;
                    Ok(())
                })?;
                if merged_count != emitted { return Err(invalid()); }
                self.operations.resolved_merged = self.operations.resolved_merged.checked_add(merged_count).ok_or_else(invalid)?;
                fs::remove_file(retained)?; fs::remove_file(new_path)?;
                Ok(output)
            };
            (merge(&old.ordered.starts, starts, "start", false)?, merge(&old.ordered.ends, ends, "end", true)?)
        } else { (starts, ends) };
        if merged_count != emitted { return Err(invalid()); }
        check()?; self.check()?;
        Ok(Some(Prepared { directory: directory.to_owned(), epoch, revision: self.root.revision,
            normalized_offset: self.root.normalized_offset, projected_count: expected, resolved_count: emitted,
            ordered: Ordered { starts, ends, revision: self.root.revision, failed: self.failed.clone(), source_failed: self.source_failed.clone() } }))
    }
    fn minimum_change(&mut self, epoch: u64, previous: Option<&Prepared>, check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Key>> {
        let (revision, offset) = previous.map_or((0, 0), |p| (p.revision, p.normalized_offset));
        let mut input = Records::<Observation>::open_checked(&self.directory.join("normalized.jsonl"), check)?;
        input.reader.seek(SeekFrom::Start(offset))?;
        let mut seen = revision;
        let mut minimum = None;
        while seen < self.root.revision {
            let row = input.next(); input.check()?;
            let row = row.ok_or_else(invalid)?;
            self.operations.normalized_discovery_read = self.operations.normalized_discovery_read.checked_add(1).ok_or_else(invalid)?;
            seen = seen.checked_add(1).ok_or_else(invalid)?;
            if row.evidence.revision != seen || !row.valid_shape() { return Err(invalid()); }
            if row.evidence.scope.applies(epoch) { let key = source_key(&row); minimum = Some(minimum.map_or(key, |prior: Key| prior.min(key))); }
        }
        if input.reader.stream_position()? != self.root.normalized_offset { return Err(invalid()); }
        Ok(minimum)
    }
}
fn write_state(path: &Path, state: &reconcile::State) -> io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
    if bytes.len() + 32 > 32 * 1024 { return Err(invalid()); }
    let mut file = File::create_new(path)?;
    file.write_all(blake3::hash(&bytes).as_bytes())?; file.write_all(&bytes)?; file.sync_all()
}
fn read_state(path: &Path) -> io::Result<reconcile::State> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len(); if !(32..=32 * 1024).contains(&size) { return Err(invalid()); }
    let mut digest = [0; 32]; file.read_exact(&mut digest)?;
    let mut bytes = Vec::new(); file.read_to_end(&mut bytes)?;
    if blake3::hash(&bytes).as_bytes() != &digest { return Err(invalid()); }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}
fn read_dependency(reader: &mut BufReader<File>, check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Dependency>> {
    check()?; let mut bytes = Vec::new();
    let size = (&mut *reader).take(RECORD_BYTES + 1).read_until(b'\n', &mut bytes)?;
    if size == 0 { return Ok(None); }
    if size as u64 > RECORD_BYTES || bytes.last() != Some(&b'\n') { return Err(invalid()); }
    serde_json::from_slice(&bytes).map(Some).map_err(io::Error::other)
}

#[cfg(test)]
#[path = "incremental_tests.rs"]
mod tests;

fn stable_read(previous: Option<Raw>, next: Raw) -> bool {
    use super::super::raw::Source;
    let Some(previous) = previous else { return false; };
    match (previous.source, next.source) {
        (Source::Snapshot { read: old, admission: a, permission: p, generation: g },
         Source::Snapshot { read: new, admission: b, permission: q, generation: h }) =>
            a == b && old.clock == new.clock && new.before >= old.after
                && g == h && p.map(|p| p.earliest) == q.map(|q| q.earliest),
        _ => false,
    }
}
/// Root-T preparation reads only the new acknowledged normalized delta.
pub(crate) fn for_changes(stage: &Path, check: &dyn Fn() -> io::Result<()>,
    mut accept: impl FnMut(Change) -> io::Result<()>) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(RECORD_BYTES as usize, File::open(stage.join("changes.jsonl"))?);
    loop {
        check()?; let mut bytes = Vec::new();
        let size = (&mut reader).take(RECORD_BYTES + 1).read_until(b'\n', &mut bytes)?;
        if size == 0 { return Ok(()); }
        if size as u64 > RECORD_BYTES || bytes.last() != Some(&b'\n') { return Err(invalid()); }
        let change: Change = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if !change.observation.valid_shape() { return Err(invalid()); }
        accept(change)?;
    }
}
#[derive(Serialize, Deserialize)]
struct EpochValue<T> { transaction: u64, epoch: u64, value: T }
const HEAD_MAGIC: &[u8; 8] = b"SFHEAD01";
#[derive(Serialize, Deserialize)]
pub(crate) struct HeadReference { pub(crate) epoch: u64, pub(crate) transaction: u64 }
#[derive(Default)]
pub(crate) struct HeadOperations { pub(crate) sort_read: u64, pub(crate) old_read: u64, pub(crate) delta_read: u64, pub(crate) output: u64 }
fn head_path(root: &Path, relative: &str) -> io::Result<PathBuf> {
    if relative.len() > 512 || Path::new(relative).is_absolute()
        || Path::new(relative).components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return Err(invalid()); }
    Ok(root.join(relative))
}
fn head_relative(root: &Path, path: &Path) -> io::Result<String> {
    Ok(path.strip_prefix(root).map_err(|_| invalid())?.to_str().ok_or_else(invalid)?.replace('\\', "/"))
}
pub(crate) fn write_epoch_state<T: Serialize>(stage: &Path, transaction: u64,
    epoch: u64, value: &T) -> io::Result<()> {
    if epoch == 0 { return Err(invalid()); }
    #[cfg(test)]
    HEAD_PREPARE_PAUSE.with(|hook| { if let Some(hook) = hook.borrow_mut().take() { hook(); } });
    write_json(&stage.join(format!("head-{epoch}.json")), &EpochValue { transaction, epoch, value })
}
fn head_catalog_open(root: &Path, selected: &(String, u64)) -> io::Result<File> {
    let mut file = File::open(head_path(root, &selected.0)?)?;
    let mut header = [0;16]; file.read_exact(&mut header)?;
    if &header[..8] != HEAD_MAGIC || u64::from_le_bytes(header[8..].try_into().unwrap()) != selected.1
        || file.metadata()?.len() != selected.1.checked_mul(16).and_then(|n| n.checked_add(16)).ok_or_else(invalid)? { return Err(invalid()); }
    Ok(file)
}
fn head_row(file: &mut File) -> io::Result<HeadReference> {
    let mut row = [0;16]; file.read_exact(&mut row)?;
    let value = HeadReference { epoch: u64::from_le_bytes(row[..8].try_into().unwrap()), transaction: u64::from_le_bytes(row[8..].try_into().unwrap()) };
    if value.epoch == 0 || value.transaction == 0 { return Err(invalid()); } Ok(value)
}
pub(crate) fn build_head_catalog(root: &Path, stage: &Path, transaction: u64,
    previous: Option<&(String,u64)>, delta: &Path, count: u64, check: &dyn Fn() -> io::Result<()>,
    operations: &mut HeadOperations) -> io::Result<(String,u64)> {
    let sorted = sort_keyed::<HeadReference,u64>(delta, stage, "head-order", count, &|r| r.epoch,
        &mut |r, _| if r.epoch != 0 && r.transaction == transaction { Ok(()) } else { Err(invalid()) },
        &mut || { operations.sort_read = operations.sort_read.checked_add(1).ok_or_else(invalid)?; Ok(()) }, check)?;
    let mut fresh = Records::<HeadReference>::open_checked(&sorted, check)?;
    let mut old = previous.map(|p| head_catalog_open(root,p)).transpose()?;
    let mut remaining = previous.map_or(0, |p| p.1);
    let mut old_previous = 0;
    let mut next_old = |old: &mut Option<File>| -> io::Result<Option<HeadReference>> {
        if remaining == 0 { return Ok(None); }
        check()?; let row = head_row(old.as_mut().ok_or_else(invalid)?)?;
        if row.epoch <= old_previous || row.transaction > transaction { return Err(invalid()); }
        old_previous = row.epoch; remaining -= 1;
        operations.old_read = operations.old_read.checked_add(1).ok_or_else(invalid)?; Ok(Some(row))
    };
    let mut a = next_old(&mut old)?;
    let mut b = fresh.next(); fresh.check()?;
    let path = stage.join("head-catalog"); let mut output = File::create_new(&path)?;
    output.write_all(HEAD_MAGIC)?; output.write_all(&0_u64.to_le_bytes())?;
    let mut emitted = 0_u64; let mut previous_epoch = 0;
    while a.is_some() || b.is_some() {
        check()?;
        let use_fresh = b.as_ref().is_some_and(|b| a.as_ref().is_none_or(|a| b.epoch <= a.epoch));
        let row = if use_fresh {
            let row = b.take().unwrap();
            if a.as_ref().is_some_and(|a| a.epoch == row.epoch) { a = next_old(&mut old)?; }
            b = fresh.next(); fresh.check()?;
            operations.delta_read = operations.delta_read.checked_add(1).ok_or_else(invalid)?; row
        } else { let row = a.take().unwrap(); a = next_old(&mut old)?; row };
        if row.epoch <= previous_epoch { return Err(invalid()); } previous_epoch = row.epoch;
        output.write_all(&row.epoch.to_le_bytes())?; output.write_all(&row.transaction.to_le_bytes())?;
        emitted = emitted.checked_add(1).ok_or_else(invalid)?;
    }
    fresh.check()?;
    operations.output = operations.output.checked_add(emitted).ok_or_else(invalid)?;
    output.seek(SeekFrom::Start(8))?; output.write_all(&emitted.to_le_bytes())?; output.sync_all()?;
    let selected = (head_relative(root,&path)?, emitted); head_catalog_open(root,&selected)?;
    Ok(selected)
}
pub(crate) fn epoch_state<T: serde::de::DeserializeOwned>(root: &Path, epoch: u64, transaction: u64) -> io::Result<Option<T>> {
    if epoch == 0 { return Err(invalid()); } if transaction == 0 { return Ok(None); }
    let authority: Root = json(&root.join("transactions").join(transaction.to_string()).join("ROOT.version"))?;
    if authority.transaction != transaction { return Err(invalid()); }
    let Some(catalog) = authority.authority.heads else { return Ok(None); };
    let mut file = head_catalog_open(root,&catalog)?;
    let (mut lo, mut hi) = (0,catalog.1);
    while lo < hi { let mid = lo + (hi-lo)/2; file.seek(SeekFrom::Start(16+mid*16))?;
        if head_row(&mut file)?.epoch < epoch { lo=mid+1; } else { hi=mid; } }
    if lo == catalog.1 { return Ok(None); }
    file.seek(SeekFrom::Start(16+lo*16))?; let selected = head_row(&mut file)?;
    if selected.epoch != epoch { return Ok(None); }
    if selected.transaction > transaction { return Err(invalid()); }
    let state: EpochValue<T> = json(&root.join("transactions").join(selected.transaction.to_string()).join(format!("head-{epoch}.json")))?;
    if state.epoch != epoch || state.transaction != selected.transaction { return Err(invalid()); } Ok(Some(state.value))
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PreparedInfo {
    directory: PathBuf, epoch: u64, revision: u64, normalized_offset: u64,
    projected_count: u64, resolved_count: u64, starts: PathBuf, ends: PathBuf,
}
impl Prepared {
    pub(crate) fn info(&self) -> PreparedInfo {
        PreparedInfo { directory: self.directory.clone(), epoch: self.epoch, revision: self.revision,
            normalized_offset: self.normalized_offset, projected_count: self.projected_count, resolved_count: self.resolved_count,
            starts: self.ordered.starts.clone(), ends: self.ordered.ends.clone() }
    }
}
impl Store {
    pub(crate) fn load_prepared(&self, info: &PreparedInfo) -> io::Result<Prepared> {
        self.check()?;
        if info.epoch == 0 || info.revision > self.root.revision || info.normalized_offset > self.root.normalized_offset
            || !info.directory.starts_with(&self.directory) || !info.starts.starts_with(&info.directory) || !info.ends.starts_with(&info.directory) { return Err(invalid()); }
        Ok(Prepared { directory: info.directory.clone(), epoch: info.epoch, revision: info.revision,
            normalized_offset: info.normalized_offset, projected_count: info.projected_count, resolved_count: info.resolved_count,
            ordered: Ordered { starts: info.starts.clone(), ends: info.ends.clone(), revision: info.revision,
                failed: self.failed.clone(), source_failed: self.source_failed.clone() } })
    }
}

/// Private Claim dependency ordering. These values never enter the raw/native
/// evidence stream. Evidence supplies only the existing bounded sort interface.
#[derive(Clone, Serialize, Deserialize)]
struct Footprint {
    #[serde(flatten)] order: Evidence,
    original: u64,
}
impl Record for Footprint {
    fn evidence(&self) -> &Evidence { &self.order }
    fn evidence_mut(&mut self) -> &mut Evidence { &mut self.order }
}
impl Store {
    pub(crate) fn replace_footprints(&mut self, prepared: &Prepared, directory: &Path,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<(String, u64)> {
        self.check()?; check()?; fs::create_dir(directory)?;
        let mut input = BufReader::new(File::open(prepared.directory.join("dependencies.jsonl"))?);
        let fresh = directory.join("new.jsonl");
        let mut writer = BufWriter::new(File::create_new(&fresh)?);
        let mut count = 0_u64;
        while let Some(row) = read_dependency(&mut input, check)? {
            let claim = row.inference;
            if claim.group_start > claim.support_end || claim.effect_start < claim.group_start
                || claim.effect_start > claim.support_end || claim.original_revision == 0
                || claim.original_revision > prepared.revision || claim.settling_revision == 0
                || claim.settling_revision > prepared.revision { return Err(invalid()); }
            // A settling snapshot belongs to exactly one admission, giving a
            // unique key even when two admissions refine the same transition.
            let order = Evidence { revision: claim.settling_revision, scope: Scope::Admission(prepared.epoch),
                bounds: super::super::timeline::Bounds { earliest: claim.group_start, latest: claim.support_end },
                received: claim.effect_start, eligibility: super::super::timeline::Eligibility::Unknown, settled_by: None };
            write_row(&mut writer, &Footprint { order, original: claim.original_revision })?;
            count = count.checked_add(1).ok_or_else(invalid)?;
        }
        writer.flush()?; writer.get_ref().sync_all()?; drop(writer);
        let sorted = sort::<Footprint>(&fresh, directory, "new", true, Validation::Projection { seal: prepared.revision, count }, check)?;
        fs::remove_file(fresh)?;
        let (output, total) = if let Some((old, expected)) = &self.root.authority.footprints {
            let mut rows = Records::<Footprint>::open_checked(&self.directory.join(old), check)?;
            let retained = directory.join("retained");
            let mut writer = BufWriter::new(File::create_new(&retained)?);
            let (mut seen, mut kept) = (0_u64, 0_u64);
            for row in rows.by_ref() {
                self.operations.footprint_history_read = self.operations.footprint_history_read.checked_add(1).ok_or_else(invalid)?;
                seen = seen.checked_add(1).ok_or_else(invalid)?;
                if row.order.scope != Scope::Admission(prepared.epoch) { write_row(&mut writer, &row)?; kept = kept.checked_add(1).ok_or_else(invalid)?; }
            }
            rows.check()?; if seen != *expected { return Err(invalid()); }
            writer.flush()?; writer.get_ref().sync_all()?; drop(writer);
            let output = directory.join("footprints.jsonl");
            let total = merge_paths_observed::<Footprint>(&[retained.clone(), sorted.clone()], &output, true, check, &mut || {
                self.operations.footprint_merge_inputs = self.operations.footprint_merge_inputs.checked_add(1).ok_or_else(invalid)?; Ok(())
            })?;
            if total != kept.checked_add(count).ok_or_else(invalid)? { return Err(invalid()); }
            fs::remove_file(retained)?; fs::remove_file(sorted)?;
            (output, total)
        } else { (sorted, count) };
        build_blocks_for::<Footprint>(&output, total, true, check)?;
        Ok((relative(&self.directory, &output)?, total))
    }
}

/// The ingestion preparation callback cannot borrow its Store again. Read the
/// immutable footprint authority selected by the old root explicitly instead.
pub(crate) fn footprint_hits(root: &Path, authority: &Authority, revision: u64, at: SessionTimeUs,
    check: &dyn Fn() -> io::Result<()>, mut hit: impl FnMut(u64, SessionTimeUs) -> io::Result<()>) -> io::Result<u64> {
    let Some((path, count)) = &authority.footprints else { return Ok(0); };
    let path = root.join(path);
    let mut rows = Records::<Footprint>::open_checked(&path, check)?;
    rows.reader.seek(SeekFrom::Start(block_offset_order(&path, *count, (at, SessionTimeUs(i64::MIN), 0), true)?))?;
    let mut read = 0_u64;
    for row in rows.by_ref() {
        read = read.checked_add(1).ok_or_else(invalid)?;
        let Scope::Admission(epoch) = row.order.scope else { return Err(invalid()); };
        if row.order.bounds.earliest > row.order.bounds.latest || row.order.revision > revision { return Err(invalid()); }
        if row.order.bounds.earliest <= at && at <= row.order.bounds.latest { hit(epoch, row.order.bounds.earliest.min(row.order.received))?; }
    }
    rows.check()?; Ok(read)
}

#[cfg(test)]
thread_local! { static HEAD_PREPARE_PAUSE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None); }
#[cfg(test)]
pub(crate) fn fixture_head_prepare_pause(hook: impl FnOnce() + 'static) {
    HEAD_PREPARE_PAUSE.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
#[test]
fn private_head_catalog_orders_the_entire_u64_epoch_range_and_counts_metadata() {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("screen-fix-head-catalog-{}-{nonce}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let stage = root.join("stage"); fs::create_dir(&stage).unwrap();
    let delta = stage.join("delta"); let mut out = File::create_new(&delta).unwrap();
    for epoch in [u64::MAX, 1_u64 << 63, 1] {
        write_row(&mut out, &HeadReference { epoch, transaction: 1 }).unwrap();
    }
    out.sync_all().unwrap();
    let mut operations = HeadOperations::default();
    let selected = build_head_catalog(&root,&stage,1,None,&delta,3,&|| Ok(()),&mut operations).unwrap();
    let mut file = head_catalog_open(&root,&selected).unwrap();
    for epoch in [1, 1_u64 << 63, u64::MAX] { assert_eq!(head_row(&mut file).unwrap().epoch,epoch); }
    assert_eq!((operations.sort_read,operations.old_read,operations.delta_read,operations.output),(3,0,3,3));
    let next = root.join("next"); fs::create_dir(&next).unwrap();
    let delta = next.join("delta"); let mut out = File::create_new(&delta).unwrap();
    write_row(&mut out,&HeadReference { epoch: 1_u64 << 63, transaction: 2 }).unwrap(); out.sync_all().unwrap();
    let mut operations = HeadOperations::default();
    let selected = build_head_catalog(&root,&next,2,Some(&selected),&delta,1,&|| Ok(()),&mut operations).unwrap();
    assert_eq!((operations.sort_read,operations.old_read,operations.delta_read,operations.output),(1,3,1,3));
    File::options().write(true).open(root.join(&selected.0)).unwrap().set_len(16+2*16).unwrap();
    assert!(head_catalog_open(&root,&selected).is_err());
    fs::remove_dir_all(root).unwrap();
}
