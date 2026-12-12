//! Receipt-ordered staging for the attempt's still journal. Producers hand off
//! reservations and progress on the same local timeline; job results fill slots.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, mpsc,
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
    protocol::{EventRef, QpcFrequency, QpcTick, SessionTimeUs},
    platform::windows::controller::{AwakeElapsed, PauseProducer, SuspendMarks, WorkerSession},
    session::AdmissionBoundary,
};

use super::{ProbeError, clock, live_repair::ImageProgress, pipeline::{Wake, channel}, stills::StillRow, unavailable};

const SLOTS: usize = 1024;
const WAIT: Duration = Duration::from_secs(15);

struct Budget {
    wake: Arc<Wake>,
    slots: AtomicUsize,
}

#[derive(Clone, Copy)]
struct Omitted {
    count: std::num::NonZeroU64,
    first: SessionTimeUs,
    last: SessionTimeUs,
}

impl Budget {
    fn notify(&self) { self.wake.publish(); }
}

type Omissions = BTreeMap<LossReason, Omitted>;

impl Omitted {
    fn one(at: SessionTimeUs) -> Self {
        Self { count: std::num::NonZeroU64::MIN, first: at, last: at }
    }

    fn add_to(self, pending: &mut Omissions, reason: LossReason) {
        pending.entry(reason).and_modify(|gap| {
            gap.count = gap.count.saturating_add(self.count.get());
            gap.first = gap.first.min(self.first);
            gap.last = gap.last.max(self.last);
        }).or_insert(self);
    }
}

fn merge_omissions(into: &mut Omissions, batch: Omissions) {
    for (reason, gap) in batch { gap.add_to(into, reason); }
}

impl Merge {
    /// Omissions that every earlier still row has already passed, in ascending last receipt.
    fn take_gaps(&mut self, before: Option<SessionTimeUs>, first_row: SessionTimeUs) -> Vec<(LossReason, Omitted)> {
        let pending = &mut self.omitted;
        let mut ready: Vec<_> = pending.iter().filter(|(_, gap)| before.is_none_or(|limit| gap.last < limit) && gap.last <= first_row)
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

// An accepted fallback makes one private registration public. If the registration
// disappears before delivery, its loss travels on the existing omissions channel.
struct PendingLoss {
    sender: Option<channel::Sender<Omissions>>,
    eviction: Option<mpsc::Receiver<()>>,
    at: SessionTimeUs,
}

impl PendingLoss {
    // The FIFO signals displacement before dropping the registration. Once the
    // owner has taken it, an update can still arrive just after its final poll.
    fn reason(&self) -> LossReason {
        if self.eviction.as_ref().is_some_and(|notice| notice.try_recv().is_ok()) {
            LossReason::QueueOverflow
        } else {
            LossReason::ProducerStall
        }
    }
}

impl Drop for PendingLoss {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            sender.send_merged(BTreeMap::from([(self.reason(), Omitted::one(self.at))]), merge_omissions);
        }
    }
}

enum Update {
    Fallback(StillRow, Option<mpsc::Receiver<EventRef>>, PendingLoss),
    Selected(u8),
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
    slot: Arc<()>,
    index: u8,
    completed: Option<Completed>,
}

/// A handle that finishes one half of its slot: the only half, or the
/// before (0) or seen (1) half of a paired row.
pub(super) struct Reservation {
    result: channel::Sender<Half>,
    budget: Arc<Budget>,
    shared: Option<Arc<()>>,
    at: SessionTimeUs,
    half: u8,
    updates: mpsc::SyncSender<Update>,
    eviction: Option<mpsc::Receiver<()>>,
    selected: bool,
}

impl Reservation {
    pub fn selected(&mut self) {
        if !self.selected {
            self.selected = true;
            let _ = self.updates.try_send(Update::Selected(self.half));
            self.budget.notify();
        }
    }

    pub fn attach_fallback(&mut self, lane: &Rows, fallback: StillRow, link: Option<mpsc::Receiver<EventRef>>) -> Result<(), LossReason> {
        let loss = PendingLoss {
            sender: Some(lane.0.losses.clone()), eviction: self.eviction.take(), at: self.at,
        };
        let sent = match self.updates.try_send(Update::Fallback(fallback, link, loss)) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(Update::Fallback(_, _, mut loss))) => {
                // The caller accounts a rejected update.
                loss.sender = None;
                Err(loss.reason())
            }
            Err(mpsc::TrySendError::Full(Update::Fallback(_, _, mut loss))) => {
                loss.sender = None;
                Err(LossReason::QueueOverflow)
            }
            Err(_) => unreachable!("only a fallback was submitted"),
        };
        self.budget.notify();
        sent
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
    updates: mpsc::Receiver<Update>,
    eviction: Option<mpsc::SyncSender<()>>,
    fallback: Option<StillRow>,
    link: Option<mpsc::Receiver<EventRef>>,
    event: Option<EventRef>,
    selected: u8,
    producer: Arc<Progress>,
    shared: Arc<()>,
    /// The halves still owed, and the ones received by index.
    remaining: u8,
    halves: [Option<Completed>; 2],
    _charge: Charge,
}

impl Slot {
    fn receive_updates(&mut self) {
        for update in self.updates.try_iter() {
            match update {
                Update::Fallback(row, link, mut loss) => {
                    loss.sender = None;
                    self.fallback = Some(row);
                    self.link = link;
                }
                Update::Selected(index) => self.selected |= 1 << index,
            }
        }
    }

    fn waiting_for_owner(&self, now: Instant) -> bool {
        now < self.deadline || (self.remaining & !self.selected == 0
            && !self.producer.excluded.load(Ordering::Acquire))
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
}

struct Producer {
    losses: channel::Sender<Omissions>,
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
    pub fn event_links(&self, senders: Vec<mpsc::SyncSender<EventRef>>) -> Option<crate::package::journal::EventLinks> {
        (!senders.is_empty()).then(|| crate::package::journal::EventLinks { senders, wake: Arc::clone(&self.0.budget.wake) })
    }
    /// A failed reservation reports why, so a public caller can account it with `note_loss`.
    pub fn reserve(&self, at: SessionTimeUs, fallback: Option<StillRow>) -> Result<Reservation, LossReason> {
        self.reserve_halves(at, fallback, 1, None)
    }

    /// Reserve a public row; a failure is accounted as a loss.
    pub fn reserve_public(&self, at: SessionTimeUs, fallback: StillRow, link: Option<mpsc::Receiver<EventRef>>) -> Option<Reservation> {
        self.reserve_halves(at, Some(fallback), 1, link).inspect_err(|reason| self.note_loss(at, *reason)).ok()
    }

    /// One row of a pre-motion or pre-action trigger, finished by its before
    /// and seen halves (IMG-2). Its fallback is set at approval.
    pub fn reserve_pair(&self, at: SessionTimeUs) -> Result<[Reservation; 2], LossReason> {
        let before = self.reserve_halves(at, None, 2, None)?;
        let seen = Reservation { result: before.result.clone(), budget: Arc::clone(&before.budget), shared: before.shared.clone(), at, half: 1, updates: before.updates.clone(), eviction: None, selected: false };
        Ok([before, seen])
    }

    fn reserve_halves(&self, at: SessionTimeUs, fallback: Option<StillRow>, halves: u8, link: Option<mpsc::Receiver<EventRef>>) -> Result<Reservation, LossReason> {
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
        let shared = Arc::new(());
        // One fallback and one selection per half.
        let (updates, incoming) = mpsc::sync_channel(3);
        // Only a private reservation may need the reason after its registration is gone.
        let (eviction, lost) = fallback.is_none().then(|| mpsc::sync_channel(1)).unzip();
        let slot = Slot { eviction, at, deadline: Instant::now() + WAIT, updates: incoming, fallback, link, event: None, selected: 0, producer: producer.progress.clone(),
            shared: Arc::clone(&shared), remaining: (1 << halves) - 1, halves: [None, None], _charge: charge };
        let sender = producer.send.as_ref().expect("live row producer");
        match sender.send_counted(slot, |lost| {
            if let Some(notice) = &lost.eviction { let _ = notice.try_send(()); }
            lost.fallback.as_ref().map(|_| lost.at)
        }) {
            channel::Delivery::Evicted(Some(receipt)) => self.note_loss(receipt, LossReason::QueueOverflow),
            channel::Delivery::Closed => return Err(LossReason::StagingPressure),
            channel::Delivery::Queued | channel::Delivery::Evicted(None) => {}
        }
        Ok(Reservation { result: producer.halves.clone(), budget: Arc::clone(&producer.budget), shared: Some(shared), at, half: 0, updates, eviction: lost, selected: false })
    }

    /// Called only after offering every earlier logical row or accounting for
    /// an explicitly lost, approved receipt. Private losses are never counted here.
    pub fn advance(&self, before: SessionTimeUs) {
        self.0.progress.before.fetch_max(before.0, Ordering::Release);
        self.0.budget.notify();
    }

    pub fn note_loss(&self, at: SessionTimeUs, reason: LossReason) {
        self.0.losses.send_merged(BTreeMap::from([(reason, Omitted::one(at))]), merge_omissions);
    }
}

struct Lane {
    progress: Arc<Progress>,
    before: SessionTimeUs,
    /// The QPC time and suspend sequence at which `before` last changed.
    changed: Option<(QpcTick, u64)>,
    excluded: bool,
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
/// lanes, and the pause cutoff it last flushed for.
pub(super) struct StillJournal {
    merge: Merge,
    flushed: Option<AdmissionBoundary>,
    next: Option<Instant>,
}

impl StillJournal {
    pub fn next_deadline(&self) -> Option<Instant> { self.next }
    pub fn receive_inputs(&mut self) { self.merge.receive_inputs(); }
    /// One registration lane per producer; all completions reach the writer
    /// through its bounded input regardless of the current receipt head.
    pub fn new(count: usize, wake: Arc<Wake>) -> (Vec<Rows>, Self) {
        let (rows, merge) = Merge::new(count, wake);
        (rows, Self { merge, flushed: None, next: None })
    }

    /// Publish the certified prefix and finish a pause after its journal flush.
    pub fn service(&mut self, journal: &mut JournalIngress, session: &WorkerSession, pause: Option<AdmissionBoundary>, frequency: QpcFrequency, live: Option<&ImageProgress>)
        -> Result<(), ProbeError>
    {
        let awake = Awake { now: clock::qpc()?, marks: session.suspend_marks(), frequency };
        let now = Instant::now();
        self.merge.publish_prefix(journal, now, Some(&awake), live)?;
        self.next = self.merge.next_deadline(&awake, now);
        if let Some(pause) = pause.filter(|pause| self.flushed != Some(*pause))
            && self.merge.includes(pause.time)
        {
            let session = session.clone();
            journal.flush_then(Flush::Os, pause.time, move || session.finish_pause(pause, PauseProducer::Stills))?;
            self.flushed = Some(pause);
        }
        Ok(())
    }

    /// Publish the rest of the journal once every lane closed.
    pub fn finish(&mut self, journal: &mut JournalIngress, live: Option<&ImageProgress>) -> Result<(), ProbeError> {
        self.merge.finish(journal, live)
    }

    pub fn report_transport(&self) {
        crate::devlog::devlog!("stills", "registrations={:?} half_completions={:?} loss_batches={:?} pending_rows={}",
            self.merge.receive.counts(), self.merge.halves.counts(), self.merge.losses.counts(), self.merge.ordered.len());
    }

    /// Whether a row queued to the journal names this image (`file` relative to `raw/`).
    pub fn references(&self, file: &str) -> bool {
        self.merge.references(file)
    }
}

struct Merge {
    losses: channel::Receiver<Omissions>,
    omitted: Omissions,
    receive: channel::Receiver<Slot>,
    halves: channel::Receiver<Half>,
    lanes: Vec<Lane>,
    #[cfg(test)]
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
        let (losses, loss_batches) = channel::channel(wake.clone());
        let budget = Arc::new(Budget { wake, slots: AtomicUsize::new(0) });
        let mut rows = Vec::with_capacity(count);
        let mut lanes = Vec::with_capacity(count);
        for _ in 0..count {
            let progress = Arc::new(Progress::default());
            rows.push(Rows(Arc::new(Producer { losses: losses.clone(), progress: Arc::clone(&progress), send: Some(send.clone()), halves: complete.clone(), budget: Arc::clone(&budget) })));
            lanes.push(Lane { progress, before: SessionTimeUs(0), changed: None, excluded: false });
        }
        (rows, Self {
            receive, halves, lanes, #[cfg(test)] budget, losses: loss_batches, omitted: BTreeMap::new(), ordered: BTreeMap::new(), ordinal: 0, last: SessionTimeUs(0),
            certified_before: SessionTimeUs(0), referenced: HashSet::new(),
        })
    }

    fn finish(&mut self, journal: &mut JournalIngress, live: Option<&ImageProgress>) -> Result<(), ProbeError> {
        if self.lanes.iter().any(|lane| !lane.progress.closed.load(Ordering::Acquire)) {
            return Err(unavailable("A still producer did not close before journal finalization"));
        }
        // A closed lane no longer holds a cutoff-equal receipt. A disconnected
        // reservation resolves to its approved fallback or is silently retired.
        self.publish_prefix(journal, Instant::now(), None, live)?;
        if !self.ordered.is_empty() || !self.omitted.is_empty() || !self.losses.is_empty() {
            return Err(unavailable("The closed still journal prefix did not drain"));
        }
        Ok(())
    }

    fn references(&self, file: &str) -> bool {
        self.referenced.contains(file)
    }

    fn includes(&self, cutoff: SessionTimeUs) -> bool {
        // Retiring a slot can enqueue an omission after this pass drained losses.
        // Its wake runs the merge again before the pause flush is submitted.
        self.certified_before > cutoff
            && self.ordered.first_key_value().is_none_or(|(key, _)| key.0 > cutoff)
            && self.losses.is_empty()
    }

    fn receive_registrations(&mut self) {
        for _ in 0..channel::CAPACITY {
            let Ok(mut slot) = self.receive.try_recv() else { break; };
            slot.eviction = None;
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
    fn publish_prefix(&mut self, journal: &mut JournalIngress, now: Instant, awake: Option<&Awake>, live: Option<&ImageProgress>)
        -> Result<(), ProbeError>
    {
        let finishing = awake.is_none();
        let (before, stalled) = self.watch_lanes(awake);
        self.certified_before = before;
        for _ in 0..channel::CAPACITY {
            let Ok(batch) = self.losses.try_recv() else { break };
            merge_omissions(&mut self.omitted, batch);
        }
        self.receive_inputs();

        loop {
            let first_row = self.ordered.first_key_value().map_or(SessionTimeUs(i64::MAX), |(key, _)| key.0);
            for (reason, gap) in self.take_gaps(awake.map(|_| before), first_row) {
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
            // Observe the last reservation/half release before draining its updates.
            // A fallback sent just before disconnect must reach this same slot.
            let disconnected = slot.remaining != 0 && Arc::get_mut(&mut slot.shared).is_some();
            slot.receive_updates();
            let failed = if slot.remaining == 0 { None }
                else if disconnected { Some(false) }
                else if !finishing && slot.waiting_for_owner(now) { break; }
                else { Some(true) };
            if let Some(link) = &slot.link {
                match link.try_recv() {
                    Ok(event) => slot.event = Some(event),
                    Err(mpsc::TryRecvError::Empty) if !finishing => break,
                    Err(_) => {}
                }
            }
            let event = slot.event;
            let slot = entry.remove();
            // A slot whose halves did not all finish is its approved fallback.
            // An image that a finished half saved is then named by no row; the
            // PNG worker counts it from `references`.
            let row = match failed {
                None => slot.row(),
                Some(deadline) => {
                    let mut fallback = slot.fallback;
                    if deadline && let Some(row) = fallback.as_mut() {
                        row.deadline(finishing);
                    }
                    fallback
                }
            };
            if let Some(mut row) = row {
                if let Some(event) = event { row.link_input(event); }
                if key.0 < self.last {
                    Omitted::one(key.0).add_to(&mut self.omitted, LossReason::LateRow);
                } else {
                    let withdrawn = match live {
                        Some(live) => row.withdrawn_frames(live.withdrawal_revision(), |id| Ok(live.withdrawn(id)))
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
        if self.ordered.is_empty() && self.omitted.is_empty() && self.losses.is_empty() { return None; }
        let mut next = None;
        let mut offer = |at: Instant| { if at > now { next = Some(next.map_or(at, |old: Instant| old.min(at))); } };
        for lane in &self.lanes {
            if lane.excluded || lane.progress.closed.load(Ordering::Acquire) { continue; }
            if let Some((since, sequence)) = lane.changed {
                if let AwakeElapsed::Known(elapsed) = awake.marks.awake_elapsed(since, awake.now, sequence, awake.frequency)
                    && elapsed < WAIT { offer(now + (WAIT - elapsed)); }
            }
        }
        if let Some((key, slot)) = self.ordered.first_key_value()
            && key.0 < self.certified_before {
            offer(slot.deadline);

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
        let idle = self.ordered.is_empty() && self.omitted.is_empty() && self.losses.is_empty();
        for lane in &mut self.lanes {
            if lane.excluded || lane.progress.closed.load(Ordering::Acquire) { continue; }
            let stamp = SessionTimeUs(lane.progress.before.load(Ordering::Acquire));
            if stamp != lane.before || idle || lane.changed.is_none() {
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
        let [mut before, mut seen] = rows[0].reserve_pair(SessionTimeUs(100)).unwrap();
        merge.receive_inputs();
        let now = Instant::now();
        let key = (SessionTimeUs(100), 1);
        let slot = merge.ordered.get_mut(&key).unwrap();
        slot.deadline = now - WAIT;
        assert!(!slot.waiting_for_owner(now));
        before.selected();
        seen.selected();
        slot.receive_updates();
        let tick = WAIT.as_micros() as i64;
        let awake = |at| Awake {
            now: QpcTick(at), frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()),
            marks: SuspendMarks { sequence: 0, suspend: None, resume: None },
        };
        // The original slot deadline has passed. A moving receipt bound
        // keeps both selected halves alive across several watchdog intervals.
        for n in 0..=4 {
            rows[0].advance(SessionTimeUs(101 + n));
            let sample = awake(n * (tick / 2));
            let (bound, stalled) = merge.watch_lanes(Some(&sample));
            merge.certified_before = bound;
            assert_eq!(stalled, 0);
            assert!(merge.ordered[&key].waiting_for_owner(now));
            assert_eq!(merge.next_deadline(&sample, now), Some(now + WAIT));
        }
        // Re-announcing the same bound cannot hide a stalled open producer.
        rows[0].advance(SessionTimeUs(105));
        let last = 4 * (tick / 2);
        let almost = awake(last + tick - 1);
        assert_eq!(merge.watch_lanes(Some(&almost)).1, 0);
        assert_eq!(merge.next_deadline(&almost, now), Some(now + Duration::from_micros(1)));
        assert_eq!(merge.watch_lanes(Some(&awake(last + tick))).1, 1);
        assert!(!merge.ordered[&key].waiting_for_owner(now));
        assert!(matches!(rows[0].reserve(SessionTimeUs(106), None), Err(LossReason::ProducerStall)));
        assert_eq!(merge.watch_lanes(Some(&awake(last + tick))).1, 0);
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
        assert!(first.fallback.is_some());
        assert!(merge.ordered.values().skip(1).all(|slot| slot.remaining == 0));

        // A second operation at the same receipt loses its handoff after the
        // first empty poll. Its input reference is dropped independently.
        let at = SessionTimeUs(0);
        let mut reservation = rows[0].reserve(at, None).unwrap();
        merge.receive_registrations();
        let ordinal = merge.ordinal;
        let slot = merge.ordered.get_mut(&(at, ordinal)).unwrap();
        slot.receive_updates();
        assert!(slot.fallback.is_none());
        let fallback = fallback_row(Trigger::Checkpoint, Role::Image, at, Evidence::Unavailable(UnavailableReason::NotObserved),
            AdmissionEpoch(1), None, DropReason::MonitorRoutingUnknown);
        let (send, receive) = mpsc::sync_channel(1);
        reservation.attach_fallback(&rows[0], fallback, Some(receive)).unwrap();
        drop(reservation);
        drop(send);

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
        assert_eq!(written.len(), 2);
        assert_eq!(written[1]["reason"], "monitor_routing_unknown");
        assert_eq!(written[1]["recv_t_us"], 0);
        assert_eq!(written[1].get("event_ref"), Some(&serde_json::Value::Null));
        assert_eq!(written[0]["reason"], "save_handoff_unavailable");
        assert_eq!(written[0]["recv_t_us"], 0);
    }

    #[test]
    fn input_eviction_preserves_both_stills_and_links_only_the_surviving_action() {
        use crate::package::journal::{JournalGroup, JournalLimits, JOURNAL_CAPACITY};
        use crate::protocol::StreamId;
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("screen-fix-input-links-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let mut group = JournalGroup::default();
        let (mut input, input_owner) = group.add(StreamId::Input, root.join("input.jsonl"),
            JournalLimits::for_stream(StreamId::Input), |e| panic!("{e}"));
        let (mut stills, still_owner) = group.add(StreamId::Stills, root.join("stills.jsonl"),
            JournalLimits::for_stream(StreamId::Stills), |e| panic!("{e}"));
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let at = SessionTimeUs(1000);
        for action in 0..2 {
            let (send, receive) = mpsc::sync_channel(1);
            let reservation = rows[0].reserve_halves(at, None, 1, Some(receive)).unwrap();
            reservation.finish(saved_row());
            input.submit(at, serde_json::json!({"action": action}), rows[0].event_links(vec![send])).unwrap();
        }
        // Keep the journal idle until exactly the first Input packet is evicted.
        for _ in 1..JOURNAL_CAPACITY {
            input.try_submit(at, serde_json::json!({"other": true})).unwrap();
        }
        drop(input);
        drop(rows);
        let _ = group.service();
        merge.finish(&mut stills, None).unwrap_or_else(|e| panic!("{e}"));
        drop(stills);
        let worker = std::thread::spawn(move || group.finish());
        let summary = input_owner.finish().unwrap();
        let images = still_owner.finish().unwrap();
        worker.join().unwrap();
        let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap().lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).collect::<Vec<_>>();
        let events = read("input.jsonl");
        let saved = read("stills.jsonl");
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(summary.dropped, 1);
        assert_eq!(summary.data_rows, JOURNAL_CAPACITY as u64);
        assert_eq!(summary.gap_rows, 1);
        assert_eq!(images.dropped, 0);
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().all(|row| row["file"] == "images/a.png"));
        assert_eq!(saved[0].get("event_ref"), Some(&serde_json::Value::Null));
        let link: EventRef = serde_json::from_value(saved[1]["event_ref"].clone()).unwrap();
        assert_eq!(link.stream, StreamId::Input);
        assert_eq!(events[link.seq.0 as usize - 1]["action"], 1);
    }

    #[test]
    fn registration_eviction_counts_only_public_rows_at_their_original_receipts() {
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let mut held = Vec::new();
        for (index, time) in [5, 6, 9].into_iter().enumerate() {
            let public = index != 1;
            held.push(rows[0].reserve(SessionTimeUs(time), public.then(saved_row)).unwrap());
        }
        for _ in 0..channel::CAPACITY {
            held.push(rows[1].reserve(SessionTimeUs(20), None).unwrap());
        }
        assert_eq!(merge.receive.counts().evicted, 3);
        let mut losses = Omissions::new();
        while let Ok(batch) = merge.losses.try_recv() { merge_omissions(&mut losses, batch); }
        assert_eq!(losses.len(), 1);
        let gap = losses[&LossReason::QueueOverflow];
        assert_eq!((gap.count.get(), gap.first, gap.last), (2, SessionTimeUs(5), SessionTimeUs(9)));
    }

    #[test]
    fn late_approval_links_only_the_surviving_settled_row() {
        use crate::capture::observation::ProvisionalInputKind::{Next, PreAction};
        use crate::platform::windows::stills::{DropReason, EarlyRows};
        use crate::protocol::{AdmissionEpoch, Evidence, UnavailableReason};

        let (rows, mut merge) = Merge::new(1, Arc::default());
        let lane = &rows[0];
        let mut pair = EarlyRows::reserve(lane, SessionTimeUs(5), PreAction);
        let mut next = EarlyRows::reserve(lane, SessionTimeUs(9), Next);
        // Evict the paired row and Next, leaving Settled at the FIFO head.
        for _ in 1..channel::CAPACITY {
            drop(lane.reserve(SessionTimeUs(20), None).unwrap());
        }
        assert_eq!(merge.receive.counts().evicted, 2);
        assert!(merge.losses.is_empty());
        let geometry = Evidence::Unavailable(UnavailableReason::NotObserved);
        let missing = DropReason::MonitorRoutingUnknown;
        assert!(pair.attach_fallbacks(PreAction, geometry, AdmissionEpoch(1), SessionTimeUs(5), missing).is_empty());
        let links = next.attach_fallbacks(Next, geometry, AdmissionEpoch(1), SessionTimeUs(9), missing);
        assert_eq!(links.len(), 1);
        merge.receive_registrations();
        let slot = merge.ordered.values_mut().next().unwrap();
        assert_eq!(slot.at, SessionTimeUs(9));
        slot.receive_updates();
        assert!(slot.fallback.is_some() && slot.link.is_some());
        let mut losses = Omissions::new();
        while let Ok(batch) = merge.losses.try_recv() { merge_omissions(&mut losses, batch); }
        assert_eq!(losses.len(), 1);
        let gap = losses[&LossReason::QueueOverflow];
        assert_eq!((gap.count.get(), gap.first, gap.last), (2, SessionTimeUs(5), SessionTimeUs(9)));
    }

    #[test]
    fn fallback_loss_is_counted_only_between_acceptance_and_delivery() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let lane = &rows[0];
        let at = SessionTimeUs(25);
        let [mut before, seen] = lane.reserve_pair(at).unwrap();
        before.attach_fallback(lane, saved_row(), None).unwrap();
        let mut private = lane.reserve(at, None).unwrap();
        let mut held = (0..channel::CAPACITY).map(|_| lane.reserve(at, None).unwrap()).collect::<Vec<_>>();
        drop((before, seen));
        assert_eq!(private.attach_fallback(lane, saved_row(), None), Err(LossReason::QueueOverflow));
        drop(private);
        held[0].attach_fallback(lane, saved_row(), None).unwrap();
        merge.receive_registrations();
        merge.ordered.values_mut().next().unwrap().receive_updates();
        // An expired registration already taken by the owner was never evicted.
        drop(merge.ordered.pop_last());
        assert_eq!(held.last_mut().unwrap().attach_fallback(lane, saved_row(), None), Err(LossReason::ProducerStall));
        // A fallback can enter the channel between the final poll and retirement.
        let mut expired = merge.ordered.pop_last().unwrap().1;
        expired.receive_updates();
        held.iter_mut().rev().nth(1).unwrap().attach_fallback(lane, saved_row(), None).unwrap();
        drop(expired);
        drop(held);
        let batch = merge.losses.try_recv().unwrap();
        let gap = batch[&LossReason::QueueOverflow];
        assert_eq!((gap.count.get(), gap.first, gap.last), (1, at, at));
        let batch = merge.losses.try_recv().unwrap();
        let gap = batch[&LossReason::ProducerStall];
        assert_eq!((gap.count.get(), gap.first, gap.last), (1, at, at));
        assert!(merge.losses.is_empty());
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
        assert!(merge.losses.is_empty());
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
        assert_eq!(merge.next_deadline(&awake, now), None);
        drop(reservation);
    }

    #[test]
    fn close_drains_coalesced_omissions_without_a_following_row() {
        use crate::package::journal::{JournalLimits, JournalOwner};
        use crate::protocol::StreamId;
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let total = 3 * channel::CAPACITY;
        // Evict each public registration. Half have a fallback at reservation,
        // half receive it later. The final private slots must leave no trace.
        for n in 0..total {
            let lane = &rows[n % 2];
            let at = SessionTimeUs(n as i64);
            if n % 2 == 0 {
                drop(lane.reserve_public(at, saved_row(), None).unwrap());
            } else {
                let [mut before, seen] = lane.reserve_pair(at).unwrap();
                before.attach_fallback(lane, saved_row(), None).unwrap();
                drop((before, seen));
            }
        }
        for n in 0..channel::CAPACITY {
            drop(rows[n % 2].reserve(SessionTimeUs((total + n) as i64), None).unwrap());
        }
        assert_eq!(merge.receive.counts().evicted, total as u64);
        rows[0].note_loss(SessionTimeUs(i64::MAX), LossReason::LateRow);
        assert!(merge.losses.counts().evicted > 0);
        drop(rows);

        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-omissions-{}-{nonce}.jsonl", std::process::id()));
        let (mut ingress, writer) = JournalOwner::spawn(StreamId::Stills, path.clone(),
            JournalLimits::for_stream(StreamId::Stills), |_| {}).unwrap();
        merge.finish(&mut ingress, None).unwrap_or_else(|e| panic!("{e}"));
        drop(ingress);
        let summary = writer.finish().unwrap();
        let data = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(summary.offered, total as u64 + 1);
        assert_eq!(summary.dropped, summary.offered);
        let gaps: Vec<serde_json::Value> = data.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(gaps.len(), 2);
        assert_eq!(gaps[0]["reason"], "queue_overflow");
        assert_eq!(gaps[0]["count"], total as u64);
        assert_eq!(gaps[0]["first_recv_t_us"], 0);
        assert_eq!(gaps[0]["last_recv_t_us"], total as i64 - 1);
        assert_eq!(gaps[1]["reason"], "late_row");
        assert_eq!(gaps[1]["count"], 1);
        assert_eq!(gaps[1]["last_recv_t_us"], i64::MAX);
    }

    #[test]
    fn pause_waits_for_a_loss_enqueued_during_slot_retirement() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let cutoff = SessionTimeUs(25);
        let mut row = rows[0].reserve(cutoff, None).unwrap();
        merge.receive_registrations();
        merge.certified_before = SessionTimeUs(26);
        let mut slot = merge.ordered.pop_first().unwrap().1;
        slot.receive_updates();
        row.attach_fallback(&rows[0], saved_row(), None).unwrap();
        drop(slot);
        assert!(!merge.includes(cutoff));

        // The next service pass publishes the loss even without a later row.
        let batch = merge.losses.try_recv().unwrap();
        merge_omissions(&mut merge.omitted, batch);
        let gaps = merge.take_gaps(Some(merge.certified_before), SessionTimeUs(i64::MAX));
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].0, LossReason::ProducerStall);
        assert_eq!(gaps[0].1.last, cutoff);
        assert!(merge.includes(cutoff));
    }

    #[test]
    fn e4_omission_only_lane_stall_expires_without_new_input() {
        let (_rows, mut merge) = Merge::new(1, Arc::default()); // keep the stalled producer open
        Omitted::one(SessionTimeUs(100)).add_to(&mut merge.omitted, LossReason::LateRow);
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
        let gaps = merge.take_gaps(Some(before), SessionTimeUs(i64::MAX));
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
