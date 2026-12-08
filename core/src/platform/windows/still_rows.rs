//! Receipt-ordered staging for the attempt's still journal. Producers hand off
//! reservations and progress on the same local timeline; job results fill slots.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    capture::frame::FrameCoverage,
    package::{
        diagnostics::{Failure, FailureComponent},
        journal::{Flush, HealthRecord, JournalIngress, Submit},
        outcome::{HealthKind, LossEvidence, LossReason},
    },
    protocol::{QpcFrequency, QpcTick, SessionTimeUs},
    platform::windows::controller::{AwakeElapsed, PauseProducer, SuspendMarks, WorkerSession},
    session::AdmissionBoundary,
};

use super::{ProbeError, clock, live_repair::Handle, pipeline::{Wake, channel}, stills::StillRow, unavailable};

const SLOTS: usize = 1024;
const WAIT: Duration = Duration::from_secs(15);

struct Budget {
    wake: Arc<Wake>,
    slots: AtomicUsize,
    /// At most one pending omission per loss reason.
    omitted: Mutex<BTreeMap<LossReason, Omitted>>,
}

#[derive(Clone, Copy)]
struct Omitted {
    count: std::num::NonZeroU64,
    first: SessionTimeUs,
    last: SessionTimeUs,
}

impl Budget {
    fn notify(&self) { self.wake.publish(); }
    fn omit(&self, at: SessionTimeUs, reason: LossReason) {
        let mut pending = self.omitted.lock().unwrap_or_else(PoisonError::into_inner);
        pending.entry(reason).and_modify(|omitted| {
            omitted.count = omitted.count.saturating_add(1);
            omitted.first = omitted.first.min(at);
            omitted.last = omitted.last.max(at);
        }).or_insert(Omitted { count: std::num::NonZeroU64::MIN, first: at, last: at });
        drop(pending);
        self.notify();
    }

    /// Omissions that every earlier still row has already passed, in ascending last receipt.
    fn take_gaps(&self, before: SessionTimeUs, first_row: SessionTimeUs) -> Vec<(LossReason, Omitted)> {
        let mut pending = self.omitted.lock().unwrap_or_else(PoisonError::into_inner);
        let mut ready: Vec<_> = pending.iter().filter(|(_, gap)| gap.last < before && gap.last <= first_row)
            .map(|(reason, gap)| (*reason, *gap)).collect();
        for (reason, _) in &ready {
            pending.remove(reason);
        }
        ready.sort_by_key(|(_, gap)| (gap.last, gap.first));
        ready
    }
}

struct Charge(Arc<Budget>);

impl Drop for Charge {
    fn drop(&mut self) {
        self.0.slots.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct SharedSlot {
    fallback: Option<StillRow>,
    expired: bool,
    active: [Option<Instant>; 2],
}

#[derive(Clone)]
pub(super) struct StillCoverage {
    pub visit: Arc<FrameCoverage>,
    pub last: SessionTimeUs,
}

impl StillCoverage {
    pub fn allows(&self) -> bool { self.visit.before().is_none_or(|before| self.last < before) }
}

struct Completed {
    row: StillRow,
    coverage: Option<StillCoverage>,
}

impl Completed {
    /// The row, withdrawn when its still is past its elevated visit's certified bound.
    fn publishable(mut self) -> StillRow {
        if self.coverage.as_ref().is_some_and(|coverage| !coverage.allows()) {
            self.row.withdraw_uncertified();
        }
        self.row
    }
}

/// A submitted half keeps its slot alive until the owner receives it or the
/// complete message is evicted. The shared pointer identifies equal receipts.
struct Half {
    at: SessionTimeUs,
    slot: Arc<Mutex<SharedSlot>>,
    index: u8,
    completed: Option<Completed>,
}

/// A handle that finishes one half of its slot: the only half, or the
/// before (0) or seen (1) half of a paired row.
pub(super) struct Reservation {
    result: channel::Sender<Half>,
    budget: Arc<Budget>,
    shared: Option<Arc<Mutex<SharedSlot>>>,
    at: SessionTimeUs,
    half: u8,
}

impl Reservation {
    /// The actual still owner, not the journal, renews an admitted half.
    pub fn keep_alive(&self) {
        self.shared.as_ref().expect("live row reservation").lock().unwrap_or_else(PoisonError::into_inner).active[usize::from(self.half)] = Some(Instant::now());
        self.budget.notify();
    }

    /// Transition a private slot after the causal input has a durable EventRef.
    /// This attaches the fallback to that exact operation. It does not
    /// confirm delivery of its registration to the writer.
    pub fn approve(&self, fallback: StillRow) -> bool {
        let mut shared = self.shared.as_ref().expect("live row reservation").lock().unwrap_or_else(PoisonError::into_inner);
        if shared.expired { return false; }
        shared.fallback = Some(fallback);
        drop(shared);
        self.budget.notify();
        true
    }

    pub fn suppress(self) {
        self.complete(None);
    }

    fn complete(mut self, completed: Option<Completed>) {
        let slot = self.shared.take().expect("live row reservation");
        self.result.send(Half { at: self.at, slot, index: self.half, completed });
    }

    pub fn finish(self, row: StillRow) {
        self.finish_frame(row, None);
    }

    pub fn finish_frame(self, row: StillRow, coverage: Option<StillCoverage>) {
        self.complete(Some(Completed { row, coverage }));
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // An abandoned half has no result in flight. Drop its last slot
        // reference before the wake so the owner can apply the fallback.
        if let Some(slot) = self.shared.take() {
            drop(slot);
            self.budget.notify();
        }
    }
}

struct Slot {
    at: SessionTimeUs,
    deadline: Instant,
    shared: Arc<Mutex<SharedSlot>>,
    /// The halves still owed, and the ones received by index.
    remaining: u8,
    halves: [Option<Completed>; 2],
    _charge: Charge,
}

impl Slot {
    fn waiting_for_owner(&self, now: Instant) -> bool {
        if now < self.deadline { return true; }
        let shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.active.iter().enumerate().any(|(half, at)| self.remaining & (1 << half) != 0
            && at.is_some_and(|at| now.saturating_duration_since(at) < WAIT))
    }

    /// The slot's row once every half is in; none when it was suppressed.
    fn row(self) -> Option<StillRow> {
        let [row, seen] = self.halves;
        let row = row?.publishable();
        Some(match seen {
            Some(seen) => row.join_seen(seen.publishable()),
            None => row,
        })
    }
}

#[derive(Default)]
struct Progress {
    before: AtomicI64,
    closed: AtomicBool,
    excluded: AtomicBool,
    heartbeat: Mutex<Option<Instant>>,
}

struct Producer {
    progress: Arc<Progress>,
    send: Option<channel::Sender<Slot>>,
    halves: channel::Sender<Half>,
    budget: Arc<Budget>,
}

impl Drop for Producer {
    fn drop(&mut self) {
        drop(self.send.take());
        self.progress.closed.store(true, Ordering::Release);
        self.budget.notify();
    }
}

#[derive(Clone)]
pub(super) struct Rows(Arc<Producer>);

impl Rows {
    pub fn heartbeat(&self) {
        *self.0.progress.heartbeat.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        self.0.budget.notify();
    }

    /// A failed reservation reports why, so a public caller can account it with `note_loss`.
    pub fn reserve(&self, at: SessionTimeUs, fallback: Option<StillRow>) -> Result<Reservation, LossReason> {
        self.reserve_halves(at, fallback, 1)
    }

    /// Reserve a public row; a failure is accounted as a loss.
    pub fn reserve_public(&self, at: SessionTimeUs, fallback: StillRow) -> Option<Reservation> {
        self.reserve(at, Some(fallback)).inspect_err(|reason| self.note_loss(at, *reason)).ok()
    }

    /// One row of a pre-motion or pre-action trigger, finished by its before
    /// and seen halves (IMG-2). Its fallback is set at approval.
    pub fn reserve_pair(&self, at: SessionTimeUs) -> Result<[Reservation; 2], LossReason> {
        let before = self.reserve_halves(at, None, 2)?;
        let seen = Reservation { result: before.result.clone(), budget: Arc::clone(&before.budget), shared: before.shared.clone(), at, half: 1 };
        Ok([before, seen])
    }

    fn reserve_halves(&self, at: SessionTimeUs, fallback: Option<StillRow>, halves: u8) -> Result<Reservation, LossReason> {
        let producer = &self.0;
        if producer.progress.excluded.load(Ordering::Acquire) {
            return Err(LossReason::ProducerStall);
        }
        if at.0 < producer.progress.before.load(Ordering::Relaxed) {
            return Err(LossReason::LateRow);
        }
        producer.budget.slots.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < SLOTS).then_some(count + 1)
        }).map_err(|_| LossReason::StagingPressure)?;
        let charge = Charge(Arc::clone(&producer.budget));
        let shared = Arc::new(Mutex::new(SharedSlot { fallback, expired: false, active: [None, None] }));
        let slot = Slot { at, deadline: Instant::now() + WAIT,
            shared: Arc::clone(&shared), remaining: (1 << halves) - 1, halves: [None, None], _charge: charge };
        if matches!(producer.send.as_ref().expect("live row producer").send_counted(slot, |_| ()), channel::Delivery::Closed) {
            return Err(LossReason::StagingPressure);
        }
        Ok(Reservation { result: producer.halves.clone(), budget: Arc::clone(&producer.budget), shared: Some(shared), at, half: 0 })
    }

    /// Called only after offering every earlier logical row or accounting for
    /// an explicitly lost, approved receipt. Private losses are never counted here.
    pub fn advance(&self, before: SessionTimeUs) {
        self.0.progress.before.fetch_max(before.0, Ordering::Release);
        self.0.budget.notify();
    }

    pub fn note_loss(&self, at: SessionTimeUs, reason: LossReason) {
        self.0.budget.omit(at, reason);
    }
}

struct Lane {
    progress: Arc<Progress>,
    before: SessionTimeUs,
    /// The QPC time and suspend sequence at which `before` last changed.
    changed: Option<(QpcTick, u64)>,
    excluded: bool,
    heartbeat_alive: bool,
}

/// QPC time for the lane-stall watch, which excludes sleep (S0).
struct Awake {
    now: QpcTick,
    marks: SuspendMarks,
    frequency: QpcFrequency,
}

impl Awake {
    fn mark(&self) -> (QpcTick, u64) {
        (self.now, self.marks.sequence)
    }
}

/// The still journal's writer: the receipt-ordered merge of the producer
/// lanes, and the pause cutoff and journal flush revision it last flushed for.
pub(super) struct StillJournal {
    merge: Merge,
    flushed: Option<AdmissionBoundary>,
    revision: u64,
    next: Option<Instant>,
}

impl StillJournal {
    pub fn next_deadline(&self) -> Option<Instant> { self.next }
    pub fn receive_inputs(&mut self) { self.merge.receive_inputs(); }
    /// One registration lane per producer; all completions reach the writer
    /// through its bounded input regardless of the current receipt head.
    pub fn new(count: usize, wake: Arc<Wake>) -> (Vec<Rows>, Self) {
        let (rows, merge) = Merge::new(count, wake);
        (rows, Self { merge, flushed: None, revision: 0, next: None })
    }

    /// Take the controller's current journal flush revision as served.
    pub fn open(&mut self, session: &WorkerSession) {
        self.revision = session.journal_flush_revision();
    }

    /// Publish the certified prefix. Once it includes the cutoff of a pause,
    /// flush the journal to disk and finish the pause for the stills; flush
    /// it again for each new journal flush revision.
    pub fn service(&mut self, journal: &mut JournalIngress, session: &WorkerSession, frequency: QpcFrequency, live: Option<&Handle>)
        -> Result<(), ProbeError>
    {
        let awake = Awake { now: clock::qpc()?, marks: session.suspend_marks(), frequency };
        let now = Instant::now();
        self.merge.publish_prefix(journal, now, Some(&awake), live)?;
        self.next = self.merge.next_deadline(&awake, now);
        if let Some(pause) = session.paused_cutoff().filter(|pause| self.flushed != Some(*pause))
            && self.merge.includes(pause.time)
        {
            journal.flush_wait(Flush::Os, pause.time)?;
            self.flushed = Some(pause);
            session.finish_pause(pause, PauseProducer::Stills);
        }
        let latest = session.journal_flush_revision();
        if latest != self.revision {
            journal.flush_wait(Flush::Os, self.merge.latest_receipt())?;
            self.revision = latest;
        }
        Ok(())
    }

    /// Publish the rest of the journal once every lane closed.
    pub fn finish(&mut self, journal: &mut JournalIngress, live: Option<&Handle>) -> Result<(), ProbeError> {
        self.merge.finish(journal, live)
    }

    /// Completed halves can still be waiting behind an earlier receipt. Known
    /// invalid coverage cannot keep a file alive; both valid halves may do so.
    pub fn reconcile_images(&mut self, journal: &mut JournalIngress, live: &Handle, targets: std::collections::BTreeSet<String>)
        -> std::io::Result<std::collections::BTreeSet<String>> {
        let mut retained = std::collections::BTreeSet::new();
        for slot in self.merge.ordered.values() {
            for half in slot.halves.iter().flatten() {
                if half.coverage.as_ref().is_some_and(|coverage| !coverage.allows()) { continue; }
                let mut row = half.row.value()?;
                super::repair::retained_still_images(&mut row, &targets, &mut retained, &mut |id| Ok(live.image_withdrawn(id)))?;
            }
        }
        let live = live.clone();
        let checked = targets.clone();
        let written = journal.correct_stills(move |writer| live.correct_current_stills(writer, &checked))
            .map_err(std::io::Error::other)?;
        for file in &targets {
            let raw = crate::package::raw_relative(file).ok_or_else(||
                std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid PNG journal path"))?;
            if written.contains(file) {
                self.merge.referenced.insert(raw.to_owned());
            } else {
                self.merge.referenced.remove(raw);
            }
        }
        retained.extend(written);
        Ok(retained)
    }

    /// Whether a row queued to the journal names this image (`file` relative to `raw/`).
    pub fn references(&self, file: &str) -> bool {
        self.merge.references(file)
    }
}

struct Merge {
    receive: channel::Receiver<Slot>,
    halves: channel::Receiver<Half>,
    lanes: Vec<Lane>,
    budget: Arc<Budget>,
    ordered: BTreeMap<(SessionTimeUs, u64), Slot>,
    ordinal: u64,
    last: SessionTimeUs,
    certified_before: SessionTimeUs,
    /// Every image `file` and `seen_file` of a row queued to the journal.
    referenced: HashSet<String>,
}

impl Merge {
    fn new(count: usize, wake: Arc<Wake>) -> (Vec<Rows>, Self) {
        let (send, receive) = channel::channel(wake.clone());
        let (complete, halves) = channel::channel(wake.clone());
        let budget = Arc::new(Budget { wake, slots: AtomicUsize::new(0), omitted: Mutex::default() });
        let mut rows = Vec::with_capacity(count);
        let mut lanes = Vec::with_capacity(count);
        for _ in 0..count {
            let progress = Arc::new(Progress::default());
            rows.push(Rows(Arc::new(Producer { progress: Arc::clone(&progress), send: Some(send.clone()), halves: complete.clone(), budget: Arc::clone(&budget) })));
            lanes.push(Lane { progress, before: SessionTimeUs(0), changed: None, excluded: false, heartbeat_alive: false });
        }
        (rows, Self {
            receive, halves, lanes, budget, ordered: BTreeMap::new(), ordinal: 0, last: SessionTimeUs(0),
            certified_before: SessionTimeUs(0), referenced: HashSet::new(),
        })
    }

    fn finish(&mut self, journal: &mut JournalIngress, live: Option<&Handle>) -> Result<(), ProbeError> {
        if self.lanes.iter().any(|lane| !lane.progress.closed.load(Ordering::Acquire)) {
            return Err(unavailable("A still producer did not close before journal finalization"));
        }
        // A closed lane no longer holds a cutoff-equal receipt. A disconnected
        // reservation resolves to its approved fallback or is silently retired.
        self.publish_prefix(journal, Instant::now(), None, live)?;
        crate::devlog::devlog!("stills", "registrations={:?} half_completions={:?}", self.receive.counts(), self.halves.counts());
        if !self.ordered.is_empty() {
            return Err(unavailable("The closed still journal prefix did not drain"));
        }
        Ok(())
    }

    fn latest_receipt(&self) -> SessionTimeUs { self.last }

    fn references(&self, file: &str) -> bool {
        self.referenced.contains(file)
    }

    fn includes(&self, cutoff: SessionTimeUs) -> bool {
        self.certified_before > cutoff && self.ordered.first_key_value().is_none_or(|(key, _)| key.0 > cutoff)
    }

    fn receive_registrations(&mut self) {
        for _ in 0..channel::CAPACITY {
            let Ok(slot) = self.receive.try_recv() else { break; };
            self.ordinal = self.ordinal.wrapping_add(1);
            self.ordered.insert((slot.at, self.ordinal), slot);
        }
    }

    fn receive_inputs(&mut self) {
        for _ in 0..channel::CAPACITY {
            let Ok(half) = self.halves.try_recv() else { break; };
            // The producer offered the registration before obtaining its
            // Reservation. It can arrive between two owner service steps.
            self.receive_registrations();
            let ties = (half.at, 0)..=(half.at, u64::MAX);
            if let Some(slot) = self.ordered.range_mut(ties).map(|(_, slot)| slot)
                .find(|slot| Arc::ptr_eq(&slot.shared, &half.slot)) {
                slot.remaining &= !(1 << half.index);
                slot.halves[usize::from(half.index)] = half.completed;
            }
        }
        self.receive_registrations();
    }

    /// Publish the certified prefix. Without `awake` the merge is finishing:
    /// every lane is closed, and every slot resolves now.
    fn publish_prefix(&mut self, journal: &mut JournalIngress, now: Instant, awake: Option<&Awake>, live: Option<&Handle>)
        -> Result<(), ProbeError>
    {
        let finishing = awake.is_none();
        let (before, stalled) = self.watch_lanes(awake);
        self.certified_before = before;
        self.receive_inputs();

        loop {
            let first_row = self.ordered.first_key_value().map_or(SessionTimeUs(i64::MAX), |(key, _)| key.0);
            for (reason, gap) in self.budget.take_gaps(before, first_row) {
                let at = self.last.max(gap.last);
                // A coalesced public loss occupies its terminal receipt.
                // Earlier valid rows keep their own receipt order.
                let loss = LossEvidence::ordinary(reason, None, gap.count, gap.first, gap.last);
                journal.record_loss(loss, at)?;
                self.last = at;
            }
            let Some(mut entry) = self.ordered.first_entry() else { break; };
            let key = *entry.key();
            if !finishing && key.0 >= before { break; }
            let slot = entry.get_mut();
            // The ordered slot, the original one/two Reservations and an
            // in-flight Half are the only strong owners. A count of one
            // therefore means every unfinished producer has disconnected.
            let failed = if slot.remaining == 0 { None }
                else if Arc::strong_count(&slot.shared) == 1 { Some(false) }
                else if !finishing && slot.waiting_for_owner(now) { break; }
                else { Some(true) };
            let slot = entry.remove();
            // A slot whose halves did not all finish is its approved fallback.
            // An image that a finished half saved is then named by no row; the
            // PNG worker counts it from `references`.
            let row = match failed {
                None => slot.row(),
                Some(deadline) => {
                    let mut shared = slot.shared.lock().unwrap_or_else(PoisonError::into_inner);
                    shared.expired = true;
                    let mut fallback = shared.fallback.take();
                    if deadline && let Some(row) = fallback.as_mut() {
                        row.deadline(finishing);
                    }
                    fallback
                }
            };
            if let Some(row) = row {
                if key.0 < self.last {
                    self.budget.omit(key.0, LossReason::LateRow);
                } else {
                    let withdrawn = match live {
                        Some(live) => row.withdrawn_frames(live.capture_revision(), |id| Ok(live.image_withdrawn(id)))
                            .map_err(|error| super::io_error("Check capture withdrawals for a pending still row", error))?,
                        None => [None; 2],
                    };
                    let mut row = row.value().map_err(|error| super::io_error("Encode a still row", error.into()))?;
                    if withdrawn.iter().any(Option::is_some) {
                        // A completed half can remain behind an earlier receipt while
                        // its capture is withdrawn. Preserve an independent seen use.
                        super::repair::correct_still_row(&mut row, &mut |_, _, _| Ok(true),
                            &mut |id| Ok(withdrawn.contains(&Some(id))), &mut |_, _| Ok(()))
                            .map_err(|error| super::io_error("Apply a capture withdrawal to a pending still row", error))?;
                    }
                    let files = ["file", "seen_file"].map(|field| row[field].as_str().map(str::to_owned));
                    if journal.try_submit(key.0, row)? == Submit::Queued {
                        self.referenced.extend(files.into_iter().flatten());
                    }
                    self.last = key.0;
                }
            }
        }
        if stalled != 0 {
            journal.submit_health(HealthRecord {
                kind: HealthKind::StillProgressStall,
                failure: Failure::new(FailureComponent::Stills, "Advance the still producer progress", None),
                detected: self.last, first_affected: None, ongoing: true, monitor: None, count: Some(stalled),
            })?;
        }
        journal.offer_gap(self.last)?;
        Ok(())
    }

    fn next_deadline(&self, awake: &Awake, now: Instant) -> Option<Instant> {
        if self.ordered.is_empty() && self.budget.omitted.lock().unwrap_or_else(PoisonError::into_inner).is_empty() { return None; }
        let mut next = None;
        let mut offer = |at: Instant| { if at > now { next = Some(next.map_or(at, |old: Instant| old.min(at))); } };
        for lane in &self.lanes {
            if lane.excluded || lane.progress.closed.load(Ordering::Acquire) { continue; }
            if let Some(at) = *lane.progress.heartbeat.lock().unwrap_or_else(PoisonError::into_inner)
                && at + WAIT > now {
                offer(at + WAIT);
            } else if let Some((since, sequence)) = lane.changed {
                if let AwakeElapsed::Known(elapsed) = awake.marks.awake_elapsed(since, awake.now, sequence, awake.frequency)
                    && elapsed < WAIT { offer(now + (WAIT - elapsed)); }
            }
        }
        if let Some((key, slot)) = self.ordered.first_key_value()
            && key.0 < self.certified_before {
            offer(slot.deadline);
            let shared = slot.shared.lock().unwrap_or_else(PoisonError::into_inner);
            for (half, at) in shared.active.iter().enumerate() {
                if slot.remaining & (1 << half) != 0 && let Some(at) = at { offer(*at + WAIT); }
            }
        }
        next
    }

    /// The certified receipt bound over the open lanes, and the number of
    /// lanes newly excluded because their progress stalled for `WAIT` of
    /// awake time. A sleep does not count; an interval that cannot be
    /// measured restarts the watch.
    fn watch_lanes(&mut self, awake: Option<&Awake>) -> (SessionTimeUs, u64) {
        // An Acquire snapshot taken before draining the shared reservation
        // channel includes the producer's sends preceding each Release marker.
        let mut before = SessionTimeUs(i64::MAX);
        let mut stalled = 0;
        let idle = self.ordered.is_empty() && self.budget.omitted.lock().unwrap_or_else(PoisonError::into_inner).is_empty();
        for lane in &mut self.lanes {
            if lane.excluded || lane.progress.closed.load(Ordering::Acquire) { continue; }
            let stamp = SessionTimeUs(lane.progress.before.load(Ordering::Acquire));
            let alive = lane.progress.heartbeat.lock().unwrap_or_else(PoisonError::into_inner)
                .is_some_and(|at| at.elapsed() < WAIT);
            let heartbeat_ended = std::mem::replace(&mut lane.heartbeat_alive, alive) && !alive;
            if stamp != lane.before || idle || alive || heartbeat_ended || lane.changed.is_none() {
                lane.before = stamp;
                lane.changed = awake.map(Awake::mark);
            } else if let (Some(awake), Some((since, sequence))) = (awake, lane.changed) {
                match awake.marks.awake_elapsed(since, awake.now, sequence, awake.frequency) {
                    AwakeElapsed::Known(elapsed) if elapsed >= WAIT => {
                        lane.excluded = true;
                        lane.progress.excluded.store(true, Ordering::Release);
                        stalled += 1;
                        continue;
                    }
                    AwakeElapsed::Known(_) => {}
                    AwakeElapsed::Unknown => lane.changed = Some(awake.mark()),
                }
            }
            before = before.min(stamp);
        }
        (before, stalled)
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use super::*;
    use crate::{platform::windows::stills::saved_row, protocol::{
        AdmissionEpoch, ClockOrigin, FocusGeneration, WindowId,
        ipc::{ProcessInstance, elevated::{VisitBinding, WindowInstance}},
    }};

    fn coverage(before: QpcTick, last: SessionTimeUs) -> StillCoverage {
        let visit = VisitBinding {
            epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN, witness_revision: 0,
            foreground: WindowInstance {
                window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 0 }, thread: NonZeroU32::MIN,
            },
            focus_generation: FocusGeneration(0), focus_revision: 0, resync_revision: NonZeroU64::MIN,
        };
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::MIN.saturating_add(999_999)) };
        let visit = FrameCoverage::new(visit, clock);
        visit.restrict(before);
        StillCoverage { visit: Arc::new(visit), last }
    }

    #[test]
    fn selected_half_survives_old_slot_deadline_but_not_owner_stall() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let [before, seen] = rows[0].reserve_pair(SessionTimeUs(100)).unwrap();
        let mut slot = merge.receive.try_recv().unwrap();
        let now = Instant::now();
        slot.deadline = now - WAIT;
        assert!(!slot.waiting_for_owner(now));
        before.keep_alive();
        assert!(slot.waiting_for_owner(Instant::now()));
        assert_eq!(slot.at, SessionTimeUs(100));
        slot.shared.lock().unwrap().active[0] = Some(now - WAIT - WAIT);
        assert!(!slot.waiting_for_owner(now));
        seen.keep_alive();
        assert!(slot.waiting_for_owner(Instant::now()));
        before.suppress();
        seen.suppress();
    }

    #[test]
    fn halves_reach_their_owner_before_an_earlier_row_can_release() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let head = rows[0].reserve(SessionTimeUs(1), None).unwrap();
        let [before, seen] = rows[0].reserve_pair(SessionTimeUs(2)).unwrap();
        let tied = rows[0].reserve(SessionTimeUs(2), None).unwrap();
        tied.suppress();
        seen.finish(saved_row());
        merge.receive_inputs();
        assert_eq!(merge.halves.counts().depth, 0);
        assert_eq!(merge.ordered[&(SessionTimeUs(1), 1)].remaining, 1);
        assert_eq!(merge.ordered[&(SessionTimeUs(2), 2)].remaining, 1);
        assert!(merge.ordered[&(SessionTimeUs(2), 2)].halves[1].is_some());
        assert_eq!(merge.ordered[&(SessionTimeUs(2), 3)].remaining, 0);
        before.finish(saved_row());
        merge.receive_inputs();
        assert_eq!(merge.ordered[&(SessionTimeUs(2), 2)].remaining, 0);
        drop(head);
    }

    #[test]
    fn displaced_half_uses_its_own_original_fallback_without_blocking_others() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        use crate::platform::windows::stills::{fallback_row, DropReason, Role, Trigger};
        use crate::protocol::{Evidence, StreamId, UnavailableReason};
        use crate::package::journal::{JournalLimits, JournalOwner};
        for n in 0..=channel::CAPACITY {
            let at = SessionTimeUs(n as i64);
            let fallback = fallback_row(Trigger::Checkpoint, Role::Image, at, Evidence::Unavailable(UnavailableReason::NotObserved),
                AdmissionEpoch(1), None, DropReason::SaveHandoffUnavailable);
            let reservation = rows[0].reserve(at, Some(fallback)).unwrap();
            merge.receive_registrations();
            reservation.suppress();
        }
        merge.receive_inputs();
        assert_eq!(merge.halves.counts().evicted, 1);
        let first = &merge.ordered[&(SessionTimeUs(0), 1)];
        assert_eq!(first.remaining, 1);
        assert_eq!(Arc::strong_count(&first.shared), 1);
        assert!(first.shared.lock().unwrap().fallback.is_some());
        assert!(merge.ordered.values().skip(1).all(|slot| slot.remaining == 0));

        // Exercise the existing fallback through the real ordered journal.
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-half-fallback-{}-{nonce}.jsonl", std::process::id()));
        let (mut ingress, writer) = JournalOwner::spawn(StreamId::Stills, path.clone(),
            JournalLimits::for_stream(StreamId::Stills), |_| {}).unwrap();
        drop(rows);
        merge.finish(&mut ingress, None).unwrap_or_else(|error| panic!("{error}"));
        drop(ingress);
        writer.finish().unwrap();
        let bytes = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let written = bytes.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).collect::<Vec<_>>();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0]["reason"], "save_handoff_unavailable");
        assert_eq!(written[0]["recv_t_us"], 0);
    }

    #[test]
    fn lost_registration_cannot_complete_a_different_slot_at_the_same_receipt() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let at = SessionTimeUs(25);
        let lost = rows[0].reserve(at, None).unwrap();
        let retained = (0..channel::CAPACITY).map(|_| rows[0].reserve(at, None).unwrap()).collect::<Vec<_>>();
        lost.finish(saved_row());
        merge.receive_inputs();
        assert_eq!(merge.receive.counts().evicted, 1);
        assert_eq!(merge.budget.slots.load(Ordering::Acquire), channel::CAPACITY);
        assert_eq!(merge.ordered.len(), channel::CAPACITY);
        assert!(merge.ordered.values().all(|slot| slot.remaining == 1 && slot.halves[0].is_none()));
        assert!(!merge.references("images/a.png"));
        drop(retained);
    }

    #[test]
    fn e4_row_disconnect_is_visible_before_notification() {
        let wake = Arc::new(Wake::default());
        let (rows, mut journal) = StillJournal::new(1, wake.clone());
        let reservation = rows[0].reserve(SessionTimeUs(10), None).unwrap();
        let slot = journal.merge.receive.try_recv().unwrap();
        assert!(wake.take());
        drop(reservation);
        assert!(wake.take());
        assert_eq!(Arc::strong_count(&slot.shared), 1);
        drop(rows);
        assert!(wake.take());
        assert!(journal.merge.lanes[0].progress.closed.load(Ordering::Acquire));
        assert_eq!(journal.merge.receive.try_recv().err(), Some(concurrent_queue::PopError::Closed));
    }

    #[test]
    fn e4_row_deadline_uses_service_snapshot_and_keeps_owner_extension() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let reservation = rows[0].reserve(SessionTimeUs(10), None).unwrap();
        let mut slot = merge.receive.try_recv().unwrap();
        let now = Instant::now();
        slot.deadline = now + Duration::from_micros(1);
        merge.ordered.insert((SessionTimeUs(10), 1), slot);
        merge.certified_before = SessionTimeUs(11);
        drop(rows);
        let awake = Awake { now: QpcTick(0), frequency: QpcFrequency(NonZeroU64::MIN),
            marks: SuspendMarks { sequence: 0, suspend: None, resume: None } };
        let at = merge.next_deadline(&awake, now).unwrap();
        assert_eq!(at, now + Duration::from_micros(1));
        // If actual time has passed at, the caller parks for ZERO and services
        // again; it must not recalculate with a newer snapshot and lose it.
        assert_eq!(at.saturating_duration_since(at + WAIT), Duration::ZERO);
        let slot = merge.ordered.values_mut().next().unwrap();
        slot.deadline = now - WAIT;
        slot.shared.lock().unwrap().active[0] = Some(now);
        assert_eq!(merge.next_deadline(&awake, now), Some(now + WAIT));
        drop(reservation);
    }

    #[test]
    fn e4_omission_only_lane_stall_expires_without_new_input() {
        let (_rows, mut merge) = Merge::new(1, Arc::default()); // keep the stalled producer open
        merge.budget.omit(SessionTimeUs(100), LossReason::LateRow);
        let marks = SuspendMarks { sequence: 0, suspend: None, resume: None };
        let frequency = QpcFrequency(NonZeroU64::new(1_000_000).unwrap());
        let first = Awake { now: QpcTick(0), marks, frequency };
        assert_eq!(merge.watch_lanes(Some(&first)).1, 0);
        let now = Instant::now();
        assert_eq!(merge.next_deadline(&first, now), Some(now + WAIT));
        let expired = Awake { now: QpcTick(WAIT.as_micros() as i64 + 1), marks, frequency };
        let (before, stalled) = merge.watch_lanes(Some(&expired));
        assert_eq!(stalled, 1, "an omission is pending work, not an idle lane");
        assert!(merge.lanes[0].excluded);
        let gaps = merge.budget.take_gaps(before, SessionTimeUs(i64::MAX));
        assert_eq!(gaps.len(), 1, "the omission must pass the certified prefix");
        assert_eq!(gaps[0].1.last, SessionTimeUs(100));
    }

    /// A still past its elevated visit's certified bound becomes a dropped row.
    #[test]
    fn publishable_bytes() -> serde_json::Result<()> {
        let uncertified = Completed { row: saved_row(), coverage: Some(coverage(QpcTick(50), SessionTimeUs(100))) };
        assert_eq!(serde_json::to_string(&uncertified.publishable().value()?)?,
            r#"{"adjustment":null,"admission_epoch":3,"element":null,"event_ref":null,"file":null,"frame":null,"frame_obs_id":null,"geometry":{"epoch":2,"monitor":1},"height":null,"kind":"still_dropped","monitor":1,"outcome":{"kind":"dropped","reason":"elevated_frame_uncertified"},"reason":"elevated_frame_uncertified","role":"before","save":null,"scroll_device":null,"settled_confirmed_t_us":null,"source_t_us":null,"trigger":"pre_action","trigger_t_us":1000,"width":null}"#);
        let certified = Completed { row: saved_row(), coverage: Some(coverage(QpcTick(200), SessionTimeUs(100))) };
        assert_eq!(certified.publishable().value()?, saved_row().value()?);
        Ok(())
    }
}
