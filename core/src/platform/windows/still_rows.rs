//! Receipt-ordered staging for the attempt's still journal. Producers hand off
//! reservations and progress on the same local timeline; job results fill slots.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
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

use super::{ProbeError, clock, stills::StillRow, unavailable};

const SLOTS: usize = 1024;
const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Budget {
    wake: OnceLock<Arc<super::pipeline::Wake>>,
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
    fn notify(&self) { if let Some(wake) = self.wake.get() { wake.publish(); } }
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

/// A handle that finishes one half of its slot: the only half, or the
/// before (0) or seen (1) half of a paired row.
pub(super) struct Reservation {
    result: Option<SyncSender<(u8, Option<Completed>)>>,
    budget: Arc<Budget>,
    shared: Arc<Mutex<SharedSlot>>,
    half: u8,
}

impl Reservation {
    /// The actual still owner, not the journal, renews an admitted half.
    pub fn keep_alive(&self) {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).active[usize::from(self.half)] = Some(Instant::now());
        self.budget.notify();
    }

    /// Transition a private slot after the causal input has a durable EventRef.
    /// The producer owns the terminal row even if a monitor has stopped.
    pub fn approve(&self, fallback: StillRow) -> bool {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.expired { return false; }
        shared.fallback = Some(fallback);
        drop(shared);
        self.budget.notify();
        true
    }

    pub fn suppress(self) {
        let _ = self.result.as_ref().expect("live row reservation").try_send((self.half, None));
    }

    pub fn finish(self, row: StillRow) {
        self.finish_frame(row, None);
    }

    pub fn finish_frame(self, row: StillRow, coverage: Option<StillCoverage>) {
        let _ = self.result.as_ref().expect("live row reservation").try_send((self.half, Some(Completed { row, coverage })));
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Disconnect the last sender BEFORE notifying the merge owner.
        drop(self.result.take());
        self.budget.notify();
    }
}

struct Slot {
    at: SessionTimeUs,
    deadline: Instant,
    result: Receiver<(u8, Option<Completed>)>,
    shared: Arc<Mutex<SharedSlot>>,
    /// The halves still owed, and the ones received by index.
    owed: u8,
    halves: [Option<Completed>; 2],
    _charge: Charge,
}

impl Slot {
    fn waiting_for_owner(&self, now: Instant) -> bool {
        if now < self.deadline { return true; }
        let shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.active.iter().enumerate().any(|(half, at)| self.halves[half].is_none()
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
    send: Option<SyncSender<Slot>>,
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
        let seen = Reservation { result: before.result.clone(), budget: Arc::clone(&before.budget), shared: Arc::clone(&before.shared), half: 1 };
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
        let (finish, result) = sync_channel(usize::from(halves));
        let shared = Arc::new(Mutex::new(SharedSlot { fallback, expired: false, active: [None, None] }));
        producer.send.as_ref().expect("live row producer").try_send(Slot { at, deadline: Instant::now() + WAIT, result,
            shared: Arc::clone(&shared), owed: halves, halves: [None, None], _charge: charge })
            .map_err(|_| LossReason::StagingPressure)?;
        producer.budget.notify();
        Ok(Reservation { result: Some(finish), budget: Arc::clone(&producer.budget), shared, half: 0 })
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
    pub fn connect_wake(&self, wake: Arc<super::pipeline::Wake>) {
        let _ = self.merge.budget.wake.set(wake);
    }
    /// One producer lane per `count`.
    pub fn new(count: usize) -> (Vec<Rows>, Self) {
        let (rows, merge) = Merge::new(count);
        (rows, Self { merge, flushed: None, revision: 0, next: None })
    }

    /// Take the controller's current journal flush revision as served.
    pub fn open(&mut self, session: &WorkerSession) {
        self.revision = session.journal_flush_revision();
    }

    /// Publish the certified prefix. Once it includes the cutoff of a pause,
    /// flush the journal to disk and finish the pause for the stills; flush
    /// it again for each new journal flush revision.
    pub fn service(&mut self, journal: &mut JournalIngress, session: &WorkerSession, frequency: QpcFrequency)
        -> Result<(), ProbeError>
    {
        let awake = Awake { now: clock::qpc()?, marks: session.suspend_marks(), frequency };
        let now = Instant::now();
        self.merge.publish(journal, now, &awake)?;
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
    pub fn finish(&mut self, journal: &mut JournalIngress) -> Result<(), ProbeError> {
        self.merge.finish(journal)
    }

    /// Whether a row queued to the journal names this image (`file` relative to `raw/`).
    pub fn references(&self, file: &str) -> bool {
        self.merge.references(file)
    }
}

struct Merge {
    receive: Receiver<Slot>,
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
    fn new(count: usize) -> (Vec<Rows>, Self) {
        let (send, receive) = sync_channel(SLOTS);
        let budget = Arc::new(Budget::default());
        let mut rows = Vec::with_capacity(count);
        let mut lanes = Vec::with_capacity(count);
        for _ in 0..count {
            let progress = Arc::new(Progress::default());
            rows.push(Rows(Arc::new(Producer { progress: Arc::clone(&progress), send: Some(send.clone()), budget: Arc::clone(&budget) })));
            lanes.push(Lane { progress, before: SessionTimeUs(0), changed: None, excluded: false, heartbeat_alive: false });
        }
        (rows, Self {
            receive, lanes, budget, ordered: BTreeMap::new(), ordinal: 0, last: SessionTimeUs(0),
            certified_before: SessionTimeUs(0), referenced: HashSet::new(),
        })
    }

    fn finish(&mut self, journal: &mut JournalIngress) -> Result<(), ProbeError> {
        if self.lanes.iter().any(|lane| !lane.progress.closed.load(Ordering::Acquire)) {
            return Err(unavailable("A still producer did not close before journal finalization"));
        }
        // A closed lane no longer holds a cutoff-equal receipt. A disconnected
        // reservation resolves to its approved fallback or is silently retired.
        self.publish_prefix(journal, Instant::now(), None)?;
        if !self.ordered.is_empty() {
            return Err(unavailable("The closed still journal prefix did not drain"));
        }
        Ok(())
    }

    fn publish(&mut self, journal: &mut JournalIngress, now: Instant, awake: &Awake) -> Result<(), ProbeError> {
        self.publish_prefix(journal, now, Some(awake))
    }

    fn latest_receipt(&self) -> SessionTimeUs { self.last }

    fn references(&self, file: &str) -> bool {
        self.referenced.contains(file)
    }

    fn includes(&self, cutoff: SessionTimeUs) -> bool {
        self.certified_before > cutoff && self.ordered.first_key_value().is_none_or(|(key, _)| key.0 > cutoff)
    }

    /// Publish the certified prefix. Without `awake` the merge is finishing:
    /// every lane is closed, and every slot resolves now.
    fn publish_prefix(&mut self, journal: &mut JournalIngress, now: Instant, awake: Option<&Awake>)
        -> Result<(), ProbeError>
    {
        let finishing = awake.is_none();
        let (before, stalled) = self.watch_lanes(awake);
        self.certified_before = before;
        while let Ok(slot) = self.receive.try_recv() {
            self.ordinal = self.ordinal.wrapping_add(1);
            self.ordered.insert((slot.at, self.ordinal), slot);
        }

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
            let mut failed = None;
            while slot.owed != 0 {
                match slot.result.try_recv() {
                    Ok((half, completed)) => {
                        slot.owed -= 1;
                        slot.halves[usize::from(half)] = completed;
                    }
                    Err(TryRecvError::Empty) if !finishing && slot.waiting_for_owner(now) => break,
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            if slot.owed != 0 && failed.is_none() { break; }
            let slot = entry.remove();
            // A slot whose halves did not all finish is its approved fallback.
            // An image that a finished half saved is then named by no row; the
            // PNG worker counts it from `references`.
            let row = match failed {
                None => slot.row(),
                Some(error) => {
                    let mut shared = slot.shared.lock().unwrap_or_else(PoisonError::into_inner);
                    shared.expired = true;
                    let mut fallback = shared.fallback.take();
                    if error == TryRecvError::Empty && let Some(row) = fallback.as_mut() {
                        row.deadline(finishing);
                    }
                    fallback
                }
            };
            if let Some(row) = row {
                if key.0 < self.last {
                    self.budget.omit(key.0, LossReason::LateRow);
                } else {
                    let files: Vec<String> = row.images().map(str::to_owned).collect();
                    let row = row.value().map_err(|_| unavailable("Encode a still row"))?;
                    if journal.try_submit(key.0, row)? == Submit::Queued {
                        self.referenced.extend(files);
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
                if slot.halves[half].is_none() && let Some(at) = at { offer(*at + WAIT); }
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
        let (rows, merge) = Merge::new(1);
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
    fn e4_row_disconnect_is_visible_before_notification() {
        let (rows, journal) = StillJournal::new(1);
        let wake = Arc::new(super::super::pipeline::Wake::default());
        journal.connect_wake(wake.clone());
        let reservation = rows[0].reserve(SessionTimeUs(10), None).unwrap();
        let slot = journal.merge.receive.try_recv().unwrap();
        assert!(wake.take());
        drop(reservation);
        assert!(wake.take());
        assert_eq!(slot.result.try_recv().err(), Some(TryRecvError::Disconnected));
        drop(rows);
        assert!(wake.take());
        assert!(journal.merge.lanes[0].progress.closed.load(Ordering::Acquire));
        assert_eq!(journal.merge.receive.try_recv().err(), Some(TryRecvError::Disconnected));
    }

    #[test]
    fn e4_row_deadline_uses_service_snapshot_and_keeps_owner_extension() {
        let (rows, mut merge) = Merge::new(1);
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
        let (_rows, mut merge) = Merge::new(1); // keep the stalled producer open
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
