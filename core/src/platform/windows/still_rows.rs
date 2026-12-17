//! Receipt-ordered staging for the attempt's still journal. Producers hand off
//! reservations and progress on the same local timeline; job results fill slots.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    package::{
        diagnostics::{Failure, FailureComponent},
        journal::{Flush, HealthRecord, JournalFile, JournalIngress, EventKey, EventRefs},
        outcome::{HealthKind, LossEvidence, LossReason},
    },
    protocol::{QpcFrequency, QpcTick, SessionTimeUs},
    platform::windows::controller::{AwakeElapsed, PauseProducer, SuspendMarks, WorkerSession},
    session::AdmissionBoundary,
};

use super::{ProbeError, clock, live_repair::ImageProgress, pipeline::{Wake, channel}, stills::StillRow};
#[cfg(test)]
use super::unavailable;

const WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct Omitted {
    count: std::num::NonZeroU64,
    first: SessionTimeUs,
    last: SessionTimeUs,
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
    fn take_gaps(pending: &mut Omissions, before: Option<SessionTimeUs>, first_row: SessionTimeUs) -> Vec<(LossReason, Omitted)> {
        let mut ready: Vec<_> = pending.iter().filter(|(_, gap)| before.is_none_or(|limit| gap.last < limit) && gap.last <= first_row)
            .map(|(reason, gap)| (*reason, *gap)).collect();
        for (reason, _) in &ready {
            pending.remove(reason);
        }
        ready.sort_by_key(|(_, gap)| (gap.last, gap.first));
        ready
    }
}

pub(super) enum Update {
    Done(SessionTimeUs, EventKey, u8, StillRow),
    Pause(Option<AdmissionBoundary>),
    Withdrawal(super::video::Withdrawal),
    Sweep(SessionTimeUs),
}

/// A handle that finishes one half of its slot: the only half, or the
/// before (0) or seen (1) half of a paired row.
pub(super) struct Reservation {
    result: channel::Sender<Update>,
    operation: EventKey,
    pub at: SessionTimeUs,
    half: u8,
}

impl Reservation {
    pub fn operation(&self) -> EventKey { self.operation.clone() }

    pub fn finish(self, row: StillRow) {
        self.result.send(Update::Done(self.at, self.operation, self.half, row));
    }
}

// The Arc is an opaque identity with no row data or mutable state. Only
// the journal owns a Slot. No lifetime observation participates in delivery.
struct Registration {
    at: SessionTimeUs,
    producer: usize,
    operation: EventKey,
    paired: bool,
}

struct Slot {
    registration: Registration,
    halves: [Option<StillRow>; 2],
}

impl Slot {
    fn row(self, expired: bool) -> Option<StillRow> {
        let [before, seen] = self.halves;
        match (before, seen) {
            (Some(before), Some(seen)) => Some(before.join_seen(seen)),
            (Some(before), None) if self.registration.paired && !before.includes_seen() => Some(before.incomplete_pair(false, expired)),
            (None, Some(seen)) => Some(seen.incomplete_pair(true, expired)),
            (before, None) => before,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Progress {
    before: SessionTimeUs,
    // Existing readback/PNG watch. A repeated deadline is not progress.
    work_until: Option<Instant>,
}

struct Producer {
    index: usize,
    losses: channel::Sender<Omissions>,
    progress: channel::Sender<Progress>,
    send: channel::Sender<Registration>,
    halves: channel::Sender<Update>,
}

#[derive(Clone)]
pub(super) struct Rows(Arc<Producer>);

impl Rows {
    pub fn updates(&self) -> channel::Sender<Update> { self.0.halves.clone() }

    pub fn reserve(&self, at: SessionTimeUs) -> Result<Reservation, LossReason> {
        self.reserve_halves(at, 1, None)
    }

    pub fn reserve_public(&self, at: SessionTimeUs, link: Option<EventKey>) -> Option<Reservation> {
        self.reserve_halves(at, 1, link).inspect_err(|reason| self.note_loss(at, *reason)).ok()
    }

    pub fn reserve_pair(&self, at: SessionTimeUs) -> Result<[Reservation; 2], LossReason> {
        let before = self.reserve_halves(at, 2, None)?;
        let seen = Reservation { result: before.result.clone(), operation: before.operation(), at, half: 1 };
        Ok([before, seen])
    }

    fn reserve_halves(&self, at: SessionTimeUs, halves: u8, link: Option<EventKey>) -> Result<Reservation, LossReason> {
        let producer = &self.0;
        let operation = link.unwrap_or_else(|| Arc::new(at));
        let registration = Registration { at, producer: producer.index, operation: operation.clone(), paired: halves == 2 };
        producer.send.send_or_return(registration, |_| ()).map_err(|_| LossReason::ProducerStall)?;
        Ok(Reservation { result: producer.halves.clone(), operation, at, half: 0 })
    }

    pub fn advance(&self, before: SessionTimeUs) { self.advance_work(before, None); }

    pub fn advance_work(&self, before: SessionTimeUs, work_until: Option<Instant>) {
        self.0.progress.send(Progress { before, work_until });
    }

    pub fn note_loss(&self, at: SessionTimeUs, reason: LossReason) {
        self.0.losses.send(BTreeMap::from([(reason, Omitted::one(at))]));
    }
}

struct Lane {
    progress: channel::Receiver<Progress>,
    current: Progress,
    /// The QPC time and suspend sequence of the latest real progress.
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
    power: super::controller::PowerState,
    merge: Merge,
    flushed: Option<AdmissionBoundary>,
}

impl StillJournal {
    pub fn new(count: usize, wake: Arc<Wake>) -> (Vec<Rows>, Self) {
        let (rows, merge) = Merge::new(count, wake);
        (rows, Self { power: Default::default(), merge, flushed: None })
    }

    #[cfg(test)]
    pub(super) fn take_test_rows(&mut self) -> Vec<serde_json::Value> {
        self.merge.receive_inputs();
        std::mem::take(&mut self.merge.ordered).into_values()
            .filter_map(|slot| slot.row(false)).map(|row| row.value().unwrap()).collect()
    }

    /// Publish the certified prefix and finish a pause after its journal flush.
    pub fn install(mut self, group: &mut crate::package::journal::JournalGroup, mut journal: JournalIngress,
        session: WorkerSession, frequency: QpcFrequency, mut live: ImageProgress) {
        group.add_still_rows(move |file, events| {
            let finishing = self.merge.receive.is_closed() && self.merge.halves.is_closed();
            let mut deadline = None;
            let step = (|| -> Result<bool, ProbeError> {
                let awake = Awake { now: clock::qpc()?, marks: session.power().stills.receive(&mut self.power), frequency };
                let now = Instant::now();
                self.merge.publish_prefix(&mut journal, Some(&mut *file), (!finishing).then_some(&awake), Some(&mut live), events)?;
                if let Some(pause) = self.merge.pause.filter(|pause| self.flushed != Some(*pause))
                    && self.merge.includes(pause.time) {
                    file.flush(Flush::Os)?;
                    session.finish_pause(pause, PauseProducer::Stills);
                    self.flushed = Some(pause);
                }
                deadline = self.merge.next_deadline(&awake, now);
                Ok(finishing && self.merge.ordered.is_empty() && self.merge.omitted.is_empty()
                    && self.merge.losses.is_drained() && self.merge.receive.is_drained() && self.merge.halves.is_drained())
            })();
            match step {
                Ok(false) => Some(deadline),
                outcome => {
                    #[cfg(feature = "dev-log")]
                    self.report_transport();
                    if let Err(error) = outcome { super::report_attempt(&session, &error.to_error(FailureComponent::Stills)); }
                    None
                }
            }
        });
    }

    #[cfg(test)]
    pub fn receive_inputs(&mut self) { self.merge.receive_inputs(); }

    #[cfg(test)]
    pub fn finish(&mut self, journal: &mut JournalIngress, live: Option<&mut ImageProgress>) -> Result<(), ProbeError> {
        self.merge.finish(journal, live)
    }

    #[cfg(feature = "dev-log")]
    pub fn report_transport(&self) {
        crate::devlog::devlog!("stills", "registrations={:?} loss_batches={:?} pending_rows={}",
            self.merge.receive.counts(), self.merge.losses.counts(), self.merge.ordered.len());
    }

}

struct Merge {
    losses: channel::Receiver<Omissions>,
    omitted: Omissions,
    receive: channel::Receiver<Registration>,
    halves: channel::Receiver<Update>,
    lanes: Vec<Lane>,
    ordered: BTreeMap<(SessionTimeUs, u64), Slot>,
    applied_revision: u64,
    applied_bans: Option<Arc<super::context::BanSnapshot>>,
    ordinal: u64,
    last: SessionTimeUs,
    certified_before: SessionTimeUs,
    pause: Option<AdmissionBoundary>,
}

impl Merge {
    fn new(count: usize, wake: Arc<Wake>) -> (Vec<Rows>, Self) {
        let (send, receive) = channel::channel(wake.clone());
        let (complete, halves) = channel::channel(wake.clone());
        let (losses, loss_batches) = channel::channel(wake.clone());
        let mut rows = Vec::with_capacity(count);
        let mut lanes = Vec::with_capacity(count);
        for index in 0..count {
            let (send_mark, progress) = channel::channel_with_capacity(wake.clone(), 1);
            rows.push(Rows(Arc::new(Producer { index, losses: losses.clone(), progress: send_mark,
                send: send.clone(), halves: complete.clone() })));
            lanes.push(Lane { progress, current: Progress { before: SessionTimeUs(0), work_until: None }, changed: None, excluded: false });
        }
        (rows, Self {
            applied_revision: 0, applied_bans: None, receive, halves, lanes, losses: loss_batches, omitted: BTreeMap::new(), ordered: BTreeMap::new(), ordinal: 0, last: SessionTimeUs(0),
            certified_before: SessionTimeUs(0), pause: None,
        })
    }

    #[cfg(test)]
    fn finish(&mut self, journal: &mut JournalIngress, live: Option<&mut ImageProgress>) -> Result<(), ProbeError> {
        if self.lanes.iter().any(|lane| !lane.progress.is_closed()) {
            return Err(unavailable("A still producer did not close before journal finalization"));
        }
        // A closed lane no longer holds a cutoff-equal receipt. A disconnected
        // reservation is silently retired.
        self.publish_prefix(journal, None, None, live, &mut EventRefs::default())?;
        if !self.ordered.is_empty() || !self.omitted.is_empty() || !self.losses.is_empty() {
            return Err(unavailable("The closed still journal prefix did not drain"));
        }
        Ok(())
    }

    fn includes(&self, cutoff: SessionTimeUs) -> bool {
        self.certified_before > cutoff
            && self.ordered.first_key_value().is_none_or(|(key, _)| key.0 > cutoff)
            && self.losses.is_empty()
    }

    fn receive_registrations(&mut self, events: &mut EventRefs) {
        for _ in 0..channel::CAPACITY {
            let Ok(registration) = self.receive.try_recv() else { break; };
            if self.lanes[registration.producer].excluded {
                Omitted::one(registration.at).add_to(&mut self.omitted, LossReason::ProducerStall);
                continue;
            }
            events.registered(&registration.operation, registration.at);
            self.ordinal = self.ordinal.wrapping_add(1);
            self.ordered.insert((registration.at, self.ordinal), Slot {
                registration, halves: [None, None],
            });
        }
    }

    #[cfg(test)]
    fn receive_inputs(&mut self) { self.receive_inputs_with(None, &mut EventRefs::default()); }

    fn receive_inputs_with(&mut self, mut live: Option<&mut ImageProgress>, events: &mut EventRefs) -> bool {
        let mut sweep = false;
        self.receive_registrations(events);
        for _ in 0..channel::CAPACITY {
            let Ok(update) = self.halves.try_recv() else { break };
            let (at, id, index, mut row) = match update {
                Update::Pause(pause) => { self.pause = pause; continue; }
                Update::Withdrawal(info) => {
                    if let Some(progress) = live.as_deref_mut() {
                        progress.mark_active(info.id, info.captured);
                        self.apply_pending(progress);
                    }
                    continue;
                }
                Update::Sweep(now) => {
                    sweep = true;
                    if let Some(progress) = live.as_deref_mut() {
                        progress.expire(now);
                    }
                    continue;
                }
                Update::Done(at, id, index, row) => (at, id, index, row),
            };
            if !self.receive.is_empty() { self.receive_registrations(events); }
            if let Some(slot) = self.ordered.range_mut((at, 0)..=(at, u64::MAX)).map(|(_, slot)| slot)
                .find(|slot| Arc::ptr_eq(&slot.registration.operation, &id)) {
                if let Some(progress) = live.as_deref() {
                    if let Some(bans) = &progress.bans { row.apply_bans(bans.current()); }
                    row.apply_withdrawal(progress);
                }
                slot.halves[usize::from(index)] = Some(row);
            }
        }
        sweep
    }

    fn apply_pending(&mut self, live: &ImageProgress) {
        let bans = live.bans.as_ref().map(|b| b.snapshot());
        let changed = bans.is_some_and(|new| self.applied_bans.as_ref().is_none_or(|old| !Arc::ptr_eq(new, old)));
        let revision = live.withdrawal_revision();
        if !changed && revision == self.applied_revision { return; }
        for half in self.ordered.values_mut().flat_map(|slot| slot.halves.iter_mut().flatten()) {
            if changed && let Some(snapshot) = bans { half.apply_bans(snapshot); }
            if revision != self.applied_revision { half.apply_withdrawal(live); }
        }
        self.applied_revision = revision;
        self.applied_bans = bans.cloned();
    }

    /// Publish the certified prefix. Without `awake` the merge is finishing:
    /// every lane is closed, and every slot resolves now.
    fn publish_prefix(&mut self, journal: &mut JournalIngress, mut file: Option<&mut JournalFile>, awake: Option<&Awake>, mut live: Option<&mut ImageProgress>, events: &mut EventRefs)
        -> Result<(), ProbeError>
    {
        let finishing = awake.is_none();
        let (before, stalled) = self.watch_lanes(awake);
        self.certified_before = before;
        for _ in 0..channel::CAPACITY {
            let Ok(batch) = self.losses.try_recv() else { break };
            merge_omissions(&mut self.omitted, batch);
        }
        if let Some(progress) = live.as_deref_mut() { progress.receive_events(); }
        if let Some(progress) = live.as_deref() { self.apply_pending(progress); }
        let sweep = self.receive_inputs_with(live, events);

        loop {
            let entry = self.ordered.first_entry();
            let first_row = entry.as_ref().map_or(SessionTimeUs(i64::MAX), |row| row.key().0);
            for (reason, gap) in Self::take_gaps(&mut self.omitted, awake.map(|_| before), first_row) {
                let at = self.last.max(gap.last);
                // A coalesced public loss occupies its terminal receipt.
                // Earlier valid rows keep their own receipt order.
                let loss = LossEvidence::ordinary(reason, None, gap.count, gap.first, gap.last);
                journal.record_loss(loss, at)?;
                self.last = at;
            }
            let Some(entry) = entry else { break; };
            let key = *entry.key();
            if !finishing && key.0 >= before { break; }
            // A certified producer has already sent or resolved every
            // earlier operation. Consume only what this journal received.
            let slot = entry.remove();
            let event = events.take(&slot.registration.operation);
            let excluded = self.lanes[slot.registration.producer].excluded;
            let row = slot.row(excluded);
            if let Some(mut row) = row {
                if let Some(event) = event { row.link_input(event); }
                if key.0 < self.last {
                    Omitted::one(key.0).add_to(&mut self.omitted, LossReason::LateRow);
                } else {
                    let value = row.value().map_err(|error| super::io_error("Encode a still row", error.into()))?;
                    if let Some(writer) = file.as_deref_mut() {
                        #[cfg(feature = "dev-log")]
                        let missing = if event.is_none() {
                            ["pre_action", "pre_motion", "next", "settled"].into_iter()
                                .find(|name| value.get("trigger").and_then(|v| v.as_str()) == Some(*name))
                                .map(|name| (name, value.get("monitor").and_then(|v| v.as_u64())))
                        } else { None };
                        journal.append_still(writer, key.0, value)?;
                        #[cfg(feature = "dev-log")]
                        if let Some((trigger, monitor)) = missing {
                            crate::devlog::devlog!("still_link", "stage=missing trigger_us={} still_seq={} trigger={} monitor={:?} finishing={}",
                                key.0.0, writer.written_rows(), trigger, monitor, finishing);
                        }
                    } else {
                        journal.try_submit(key.0, value)?;
                    }
                    self.last = key.0;
                }
            }
        }
        if sweep { events.sweep(before); }
        if stalled != 0 {
            let record = HealthRecord {
                kind: HealthKind::StillProgressStall,
                failure: Failure::new(FailureComponent::Stills, "Advance the still producer progress", None),
                detected: self.last, first_affected: None, ongoing: true, monitor: None, count: Some(stalled),
            };
            if let Some(writer) = file.as_deref_mut() {
                journal.append_stall(writer, record)?;
            } else {
                journal.submit_health(record)?;
            }
        }
        if let Some(writer) = file {
            journal.append_pending(writer, self.last)?;
        } else {
            journal.offer_gap(self.last)?;
        }
        Ok(())
    }

    fn next_deadline(&self, awake: &Awake, now: Instant) -> Option<Instant> {
        if self.ordered.is_empty() && self.omitted.is_empty() && self.losses.is_empty() { return None; }
        let mut next = None;
        let mut offer = |at: Instant| { if at > now { next = Some(next.map_or(at, |old: Instant| old.min(at))); } };
        for lane in &self.lanes {
            if lane.excluded || lane.progress.is_closed() { continue; }
            if let Some((since, sequence)) = lane.changed {
                if let AwakeElapsed::Known(elapsed) = awake.marks.awake_elapsed(since, awake.now, sequence, awake.frequency)
                    && elapsed < WAIT { offer(now + (WAIT - elapsed)); }
            }
        }
        next
    }

    /// The certified receipt bound over the open lanes, and the number of
    /// lanes newly excluded because their progress stalled for `WAIT` of
    /// awake time. A sleep does not count; an interval that cannot be
    /// measured restarts the watch.
    fn watch_lanes(&mut self, awake: Option<&Awake>) -> (SessionTimeUs, u64) {
        // Sample progress before draining registrations sent before each marker.
        let mut before = SessionTimeUs(i64::MAX);
        let mut stalled = 0;
        let earliest = self.ordered.first_key_value().map(|(key, _)| key.0).into_iter()
            .chain(self.omitted.values().map(|loss| loss.last)).min();
        for lane in &mut self.lanes {
            if lane.excluded || lane.progress.is_closed() { continue; }
            let stamp = lane.progress.try_recv().unwrap_or(lane.current);
            // A monitor already past the head cannot stall its publication,
            // even while another monitor is still writing during Pause.
            if stamp != lane.current || earliest.is_none_or(|at| stamp.before > at) || lane.changed.is_none() {
                lane.current = stamp;
                lane.changed = awake.map(Awake::mark);
            } else if let (Some(awake), Some((since, sequence))) = (awake, lane.changed) {
                match awake.marks.awake_elapsed(since, awake.now, sequence, awake.frequency) {
                    AwakeElapsed::Known(elapsed) if elapsed >= WAIT => {
                        lane.excluded = true;
                        stalled += 1;
                        continue;
                    }
                    AwakeElapsed::Known(_) => {}
                    AwakeElapsed::Unknown => lane.changed = Some(awake.mark()),
                }
            }
            before = before.min(stamp.before);
        }
        (before, stalled)
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use super::*;
    use crate::{platform::windows::stills::saved_row, protocol::{
        EventRef, AdmissionEpoch, ClockOrigin, FocusGeneration, WindowId,
        ipc::{ProcessInstance, elevated::{VisitBinding, WindowInstance}},
    }};

    fn restricted_policy(before: QpcTick) -> super::super::context::FramePolicy {
        let visit = VisitBinding {
            epoch: AdmissionEpoch(3), source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN, witness_revision: 0,
            foreground: WindowInstance {
                window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 0 }, thread: NonZeroU32::MIN,
            },
            focus_generation: FocusGeneration(0), focus_revision: 0, resync_revision: NonZeroU64::MIN,
        };
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::MIN.saturating_add(999_999)) };
        let policy = super::super::context::FramePolicy::default();
        policy.bind_origin(clock);
        policy.restrict_elevated(visit, before);
        policy
    }

    fn restriction(before: QpcTick) -> super::super::context::BanSnapshot {
        restricted_policy(before).fixture_bans()
    }

    #[test]
    fn transfer_holds_the_row_across_real_work_progress_until_the_lane_stalls() {
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let at = SessionTimeUs(100);
        let [before, seen] = rows[1].reserve_pair(at).unwrap();
        before.finish(saved_row());
        merge.receive_inputs();
        let now = Instant::now();
        let tick = WAIT.as_micros() as i64;
        let awake = |at| Awake {
            now: QpcTick(at), frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()),
            marks: SuspendMarks { sequence: 0, suspend: None, resume: None },
        };
        // Input advances after handing off to the monitor. The monitor
        // protects the original receipt as long as work is outstanding.
        for n in 0..=4 {
            if n == 0 { rows[1].advance(SessionTimeUs(101)); }
            rows[0].advance_work(at, Some(now + Duration::from_secs(n as u64)));
            let sample = awake(n * (tick / 2));
            assert_eq!(merge.watch_lanes(Some(&sample)), (at, 0));
            assert_eq!(merge.next_deadline(&sample, now), Some(now + WAIT));
        }
        let last = 4 * (tick / 2);
        rows[0].advance_work(at, Some(now + Duration::from_secs(4)));
        let almost = awake(last + tick - 1);
        assert_eq!(merge.watch_lanes(Some(&almost)), (at, 0));
        assert_eq!(merge.next_deadline(&almost, now), Some(now + Duration::from_micros(1)));
        assert_eq!(merge.watch_lanes(Some(&awake(last + tick))), (SessionTimeUs(101), 1));
        assert!(merge.lanes[0].excluded);
        drop(seen);
    }

    #[test]
    fn visit_cut_reaches_a_completed_half_behind_an_earlier_row() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let head = rows[0].reserve(SessionTimeUs(1)).unwrap();
        let [before, seen] = rows[0].reserve_pair(SessionTimeUs(2)).unwrap();
        before.finish(super::super::stills::elevated_row(3));
        seen.finish(super::super::stills::elevated_row_at(4, SessionTimeUs(899)));
        merge.receive_inputs();
        let key = (SessionTimeUs(2), 2);
        assert!(merge.ordered[&key].halves.iter().all(Option::is_some));
        let policy = restricted_policy(QpcTick(900));
        let mut progress = ImageProgress::default();
        progress.bans = Some(policy.connect_bans(Default::default()));
        merge.apply_pending(&progress);
        // The reference must stay removed without consulting the policy again.
        drop(progress);
        drop(head);
        merge.receive_inputs();
        let row = merge.ordered.remove(&key).unwrap().row(false).unwrap().value().unwrap();
        println!("PERF_PAUSE visit_row before_removed={} seen_retained={}", row["file"].is_null(),
            row["seen_file"] == "images/a.png");
        assert_eq!(row["reason"], "elevated_frame_uncertified");
        assert!(row["file"].is_null() && row["frame"].is_null());
        assert_eq!(row["seen_file"], "images/a.png");
        assert_eq!(row["seen_frame"]["id"]["sequence"], 4);
    }

    #[test]
    fn closing_a_pair_preserves_each_surviving_role() {
        for seen_only in [false, true] {
            let (rows, mut merge) = Merge::new(1, Arc::default());
            let [before, seen] = rows[0].reserve_pair(SessionTimeUs(1)).unwrap();
            if seen_only { drop(before); seen.finish(saved_row()); }
            else { before.finish(saved_row()); drop(seen); }
            drop(rows);
            merge.receive_inputs();
            let row = merge.ordered.pop_first().unwrap().1.row(false).unwrap().value().unwrap();
            assert_eq!(row["role"], "before");
            assert_eq!(row[if seen_only { "seen_file" } else { "file" }], "images/a.png");
            assert!(row[if seen_only { "file" } else { "seen_file" }].is_null());
            assert_eq!(row[if seen_only { "outcome" } else { "seen_outcome" }]["reason"], "still_owner_closed");
        }
    }

    #[test]
    fn halves_reach_their_owner_before_an_earlier_row_can_release() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let head = rows[0].reserve(SessionTimeUs(1)).unwrap();
        let [before, seen] = rows[0].reserve_pair(SessionTimeUs(2)).unwrap();
        let tied = rows[0].reserve(SessionTimeUs(2)).unwrap();
        drop(tied);
        seen.finish(saved_row());
        merge.receive_inputs();
        assert_eq!(merge.halves.counts().depth, 0);
        assert!(merge.ordered[&(SessionTimeUs(1), 1)].halves[0].is_none());
        assert!(merge.ordered[&(SessionTimeUs(2), 2)].halves[0].is_none());
        assert!(merge.ordered[&(SessionTimeUs(2), 2)].halves[1].is_some());
        assert!(merge.ordered[&(SessionTimeUs(2), 3)].halves.iter().all(Option::is_none));
        before.finish(saved_row());
        merge.receive_inputs();
        assert!(merge.ordered[&(SessionTimeUs(2), 2)].halves.iter().all(Option::is_some));
        drop(head);
    }

    #[test]
    fn displaced_half_does_not_publish_a_fallback_or_block_later_rows() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        use crate::protocol::StreamId;
        use crate::package::journal::JournalOwner;
        for n in 0..=channel::CAPACITY {
            let at = SessionTimeUs(n as i64);
            let reservation = rows[0].reserve(at).unwrap();
            merge.receive_registrations(&mut EventRefs::default());
            reservation.finish(saved_row());
        }
        merge.receive_inputs();
        assert!(merge.halves.is_empty());
        let first = &merge.ordered[&(SessionTimeUs(0), 1)];
        assert!(first.halves[0].is_none());
        assert!(merge.ordered.values().skip(1).all(|slot| slot.halves[0].is_some()));
        let reservation = rows[0].reserve(SessionTimeUs(0)).unwrap();
        merge.receive_registrations(&mut EventRefs::default());
        drop(reservation);

        // Neither missing completion may synthesize a journal row.
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-half-fallback-{}-{nonce}.jsonl", std::process::id()));
        let (mut ingress, writer) = JournalOwner::spawn(StreamId::Stills, path.clone(),
            |_| {}).unwrap();
        drop(rows);
        merge.finish(&mut ingress, None).unwrap_or_else(|error| panic!("{error}"));
        drop(ingress);
        writer.finish().unwrap();
        let bytes = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(bytes.lines().count(), channel::CAPACITY);
    }

    #[test]
    fn displaced_done_does_not_hold_a_selected_row_on_a_moving_lane() {
        use crate::package::journal::JournalOwner;
        use crate::protocol::StreamId;
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let lost = rows[0].reserve(SessionTimeUs(1000)).unwrap();
        merge.receive_inputs();
        let key = (SessionTimeUs(1000), 1);
        lost.finish(saved_row());
        for n in 0..channel::CAPACITY {
            let other = rows[0].reserve(SessionTimeUs(1000 + n as i64)).unwrap();
            other.finish(saved_row());
        }
        merge.receive_inputs();
        assert!(merge.ordered[&key].halves[0].is_none());
        let awake = Awake { now: QpcTick(0), frequency: QpcFrequency(NonZeroU64::MIN),
            marks: SuspendMarks { sequence: 0, suspend: None, resume: None } };
        rows[0].advance(SessionTimeUs(1000));
        assert_eq!(merge.watch_lanes(Some(&awake)), (SessionTimeUs(1000), 0));
        rows[0].advance(SessionTimeUs(1000 + channel::CAPACITY as i64));
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-selected-done-{}-{nonce}.jsonl", std::process::id()));
        let (mut ingress, writer) = JournalOwner::spawn(StreamId::Stills, path.clone(),
            |_| {}).unwrap();
        merge.publish_prefix(&mut ingress, None, Some(&awake), None,
            &mut EventRefs::default()).unwrap_or_else(|e| panic!("{e}"));
        assert!(!merge.lanes[0].excluded);
        assert!(merge.ordered.is_empty());
        drop(ingress);
        let summary = writer.finish().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(summary.data_rows, channel::CAPACITY as u64);
    }

    #[test]
    fn input_eviction_preserves_both_stills_and_links_only_the_surviving_action() {
        check_input_eviction(0);
    }

    #[test]
    fn earlier_input_packets_cannot_supply_a_still_link() {
        check_input_eviction(2);
    }

    fn check_input_eviction(earlier: usize) {
        use crate::package::journal::{JournalGroup, JOURNAL_CAPACITY};
        use crate::protocol::StreamId;
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("screen-fix-input-links-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let mut group = JournalGroup::default();
        let (mut input, input_owner) = group.add(StreamId::Input, root.join("input.jsonl"),
            |e| panic!("{e}"));
        let (mut stills, still_owner) = group.add(StreamId::Stills, root.join("stills.jsonl"),
            |e| panic!("{e}"));
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let at = SessionTimeUs(1000);
        for action in 0..2 {
            let reservation = rows[0].reserve(at).unwrap();
            let key = reservation.operation();
            reservation.finish(saved_row());
            if action == 1 {
                for _ in 0..earlier {
                    input.try_submit(at, serde_json::json!({"earlier": true})).unwrap();
                }
            }
            input.submit(at, serde_json::json!({"action": action}), Some(vec![key])).unwrap();
        }
        merge.receive_inputs();
        assert_eq!(merge.ordered.len(), 2);
        // Keep the journal idle until exactly the first Input packet is evicted.
        for _ in (1 + earlier)..JOURNAL_CAPACITY {
            input.try_submit(at, serde_json::json!({"other": true})).unwrap();
        }
        drop(input);
        drop(rows);
        // In the first case service the matching Input before ordinary
        // publication. In the second only unrelated earlier rows are written.
        for _ in 0..earlier.max(1) { let _ = group.service(); }
        merge.publish_prefix(&mut stills, None, None, None, &mut group.events).unwrap_or_else(|e| panic!("{e}"));
        assert!(merge.ordered.is_empty());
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
        assert_eq!(images.dropped, 0);
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().all(|row| row["file"] == "images/a.png"));
        assert_eq!(saved[0].get("event_ref"), Some(&serde_json::Value::Null));
        if earlier == 0 {
            let link: EventRef = serde_json::from_value(saved[1]["event_ref"].clone()).unwrap();
            assert_eq!(link.stream, StreamId::Input);
            assert_eq!(events[link.seq.0 as usize - 1]["action"], 1);
        } else {
            assert_eq!(saved[1].get("event_ref"), Some(&serde_json::Value::Null));
        }
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.data_rows, JOURNAL_CAPACITY as u64);
        assert_eq!(summary.gap_rows, 0);
    }

    #[test]
    fn registration_eviction_leaves_no_synthetic_losses() {
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let mut held = Vec::new();
        for time in [5, 6, 9] {
            held.push(rows[0].reserve(SessionTimeUs(time)).unwrap());
        }
        for _ in 0..channel::CAPACITY {
            held.push(rows[1].reserve(SessionTimeUs(20)).unwrap());
        }
        assert_eq!(merge.receive.depth(), channel::CAPACITY);
        #[cfg(feature = "dev-log")]
        assert_eq!(merge.receive.counts().evicted, 3);
        assert!(merge.losses.is_empty());
        merge.receive_registrations(&mut EventRefs::default());
        assert!(merge.ordered.keys().all(|key| key.0 == SessionTimeUs(20)));
    }

    #[test]
    fn late_approval_links_only_the_surviving_settled_row() {
        use crate::capture::observation::ProvisionalInputKind::{Next, PreAction};
        use crate::platform::windows::stills::EarlyRows;
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let lane = &rows[0];
        let pair = EarlyRows::reserve(lane, SessionTimeUs(5), PreAction);
        let next = EarlyRows::reserve(lane, SessionTimeUs(9), Next);
        // Evict the paired row and Next, leaving Settled at the FIFO head.
        for _ in 1..channel::CAPACITY {
            drop(lane.reserve(SessionTimeUs(20)).unwrap());
        }
        assert_eq!(merge.receive.depth(), channel::CAPACITY);
        #[cfg(feature = "dev-log")]
        assert_eq!(merge.receive.counts().evicted, 2);
        assert!(merge.losses.is_empty());
        let mut keys = Vec::new();
        let mut next_keys = Vec::new();
        pair.append_input_links(SessionTimeUs(5), &mut keys);
        next.append_input_links(SessionTimeUs(9), &mut next_keys);
        merge.receive_registrations(&mut EventRefs::default());
        assert_eq!(merge.ordered.first_key_value().unwrap().0.0, SessionTimeUs(9));
        drop((pair, next));
        assert_eq!((keys.len(), next_keys.len()), (1, 2));
        assert!(!Arc::ptr_eq(&next_keys[0], &next_keys[1]));
        assert!(merge.losses.is_empty());
    }

    #[test]
    fn abandoned_registration_does_not_create_an_omission() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let row = rows[0].reserve(SessionTimeUs(25)).unwrap();
        merge.receive_registrations(&mut EventRefs::default());
        drop(merge.ordered.pop_first());
        row.finish(saved_row());
        merge.receive_inputs();
        assert!(merge.ordered.is_empty() && merge.losses.is_empty());
    }

    #[test]
    fn both_halves_share_one_slot_across_producers_until_retirement() {
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let at = SessionTimeUs(25);
        let [first, second] = rows[0].reserve_pair(at).unwrap();
        let other = rows[1].reserve(at).unwrap();
        first.finish(saved_row());
        merge.receive_inputs();
        assert_eq!(merge.ordered.len(), 2);
        assert!(merge.ordered[&(at, 1)].halves[1].is_none());
        second.finish(saved_row());
        merge.receive_inputs();
        assert!(merge.ordered[&(at, 1)].halves.iter().all(Option::is_some));
        assert!(merge.ordered[&(at, 2)].halves[0].is_none());
        drop(other);
    }

    #[test]
    fn lost_registration_cannot_complete_a_different_slot_at_the_same_receipt() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let at = SessionTimeUs(25);
        let lost = rows[0].reserve(at).unwrap();
        let retained = (0..channel::CAPACITY).map(|_| rows[0].reserve(at).unwrap()).collect::<Vec<_>>();
        lost.finish(saved_row());
        merge.receive_inputs();
        assert!(merge.receive.is_empty());
        #[cfg(feature = "dev-log")]
        assert_eq!(merge.receive.counts().evicted, 1);
        assert!(merge.losses.is_empty());
        assert_eq!(merge.ordered.len(), channel::CAPACITY);
        assert!(merge.ordered.values().all(|slot| slot.halves.iter().all(Option::is_none)));
        drop(retained);
    }

    #[test]
    fn dropping_a_reservation_neither_wakes_nor_sends_a_result() {
        let wake = Arc::new(Wake::default());
        let (rows, mut journal) = StillJournal::new(1, wake.clone());
        let reservation = rows[0].reserve(SessionTimeUs(10)).unwrap();
        let _registration = journal.merge.receive.try_recv().unwrap();
        assert!(wake.take());
        drop(reservation);
        assert!(!wake.take());
        assert!(journal.merge.halves.is_empty());
        drop(rows);
        assert!(wake.take());
        assert!(journal.merge.lanes[0].progress.is_closed());
        assert_eq!(journal.merge.receive.try_recv().err(), Some(concurrent_queue::PopError::Closed));
    }

    #[test]
    fn late_result_earlier_than_the_certified_prefix_is_consumed_before_release() {
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let at = SessionTimeUs(10);
        let row = rows[1].reserve(at).unwrap();
        merge.receive_registrations(&mut EventRefs::default());
        let awake = Awake { now: QpcTick(0), frequency: QpcFrequency(NonZeroU64::MIN),
            marks: SuspendMarks { sequence: 0, suspend: None, resume: None } };
        rows[0].advance_work(at, Some(Instant::now() + WAIT));
        rows[1].advance(SessionTimeUs(12));
        assert_eq!(merge.watch_lanes(Some(&awake)), (at, 0));
        row.finish(saved_row());
        rows[0].advance(SessionTimeUs(11));
        assert_eq!(merge.watch_lanes(Some(&awake)), (SessionTimeUs(11), 0));
        merge.receive_inputs();
        assert!(merge.ordered[&(at, 1)].halves[0].is_some());
    }

    #[test]
    fn close_writes_only_explicit_omissions_without_a_following_row() {
        use crate::package::journal::JournalOwner;
        use crate::protocol::StreamId;
        let (rows, mut merge) = Merge::new(2, Arc::default());
        let total = 3 * channel::CAPACITY;
        // Evict both single and paired registrations.
        for n in 0..total {
            let lane = &rows[n % 2];
            let at = SessionTimeUs(n as i64);
            if n % 2 == 0 {
                drop(lane.reserve_public(at, None).unwrap());
            } else {
                let [before, seen] = lane.reserve_pair(at).unwrap();
                drop((before, seen));
            }
        }
        for n in 0..channel::CAPACITY {
            drop(rows[n % 2].reserve(SessionTimeUs((total + n) as i64)).unwrap());
        }
        assert_eq!(merge.receive.depth(), channel::CAPACITY);
        #[cfg(feature = "dev-log")]
        assert_eq!(merge.receive.counts().evicted, total as u64);
        rows[0].note_loss(SessionTimeUs(i64::MAX), LossReason::LateRow);
        assert_eq!(merge.losses.depth(), 1);
        drop(rows);

        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-omissions-{}-{nonce}.jsonl", std::process::id()));
        let (mut ingress, writer) = JournalOwner::spawn(StreamId::Stills, path.clone(),
            |_| {}).unwrap();
        merge.finish(&mut ingress, None).unwrap_or_else(|e| panic!("{e}"));
        drop(ingress);
        let summary = writer.finish().unwrap();
        let data = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(summary.offered, 1);
        assert_eq!(summary.dropped, summary.offered);
        let gaps: Vec<serde_json::Value> = data.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0]["reason"], "late_row");
        assert_eq!(gaps[0]["count"], 1);
        assert_eq!(gaps[0]["last_recv_t_us"], i64::MAX);
    }

    #[test]
    fn pause_does_not_wait_for_retired_slots() {
        let (rows, mut merge) = Merge::new(1, Arc::default());
        let cutoff = SessionTimeUs(25);
        let row = rows[0].reserve(cutoff).unwrap();
        merge.receive_registrations(&mut EventRefs::default());
        merge.certified_before = SessionTimeUs(26);
        drop(merge.ordered.pop_first());
        row.finish(saved_row());
        merge.receive_inputs();
        assert!(merge.losses.is_empty());
        assert!(merge.includes(cutoff));
    }

    #[test]
    fn omission_at_row_receipt_needs_a_strictly_later_prefix() {
        let mut pending = Omissions::new();
        let at = SessionTimeUs(100);
        Omitted::one(at).add_to(&mut pending, LossReason::LateRow);
        Omitted::one(SessionTimeUs(101)).add_to(&mut pending, LossReason::ProducerStall);
        assert!(Merge::take_gaps(&mut pending, Some(at), at).is_empty());
        assert!(Merge::take_gaps(&mut pending, None, SessionTimeUs(99)).is_empty());
        let ready = Merge::take_gaps(&mut pending, Some(SessionTimeUs(102)), at);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].1.last, at);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[&LossReason::ProducerStall].last, SessionTimeUs(101));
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
        let gaps = Merge::take_gaps(&mut merge.omitted, Some(before), SessionTimeUs(i64::MAX));
        assert_eq!(gaps.len(), 1, "the omission must pass the certified prefix");
        assert_eq!(gaps[0].1.last, SessionTimeUs(100));
    }

    /// A still past its elevated visit's certified bound becomes a dropped row.
    #[test]
    fn publishable_bytes() -> serde_json::Result<()> {
        let mut uncertified = super::super::stills::elevated_row(3);
        uncertified.apply_bans(&restriction(QpcTick(900)));
        assert_eq!(serde_json::to_string(&uncertified.value()?)?,
            r#"{"adjustment":null,"admission_epoch":3,"element":null,"event_ref":null,"file":null,"frame":null,"frame_obs_id":null,"geometry":{"epoch":2,"monitor":1},"height":null,"kind":"still_dropped","monitor":1,"outcome":{"kind":"dropped","reason":"elevated_frame_uncertified"},"reason":"elevated_frame_uncertified","role":"before","save":null,"scroll_device":null,"settled_confirmed_t_us":null,"source_t_us":null,"trigger":"pre_action","trigger_t_us":1000,"width":null}"#);
        let mut certified = saved_row();
        certified.apply_bans(&restriction(QpcTick(901)));
        assert_eq!(certified.value()?, saved_row().value()?);
        Ok(())
    }
}
