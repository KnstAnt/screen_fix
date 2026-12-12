//! The context owner publishes only a bounded foreground admission interval.
//! Capture and video take nonblocking copies without querying a window.

use std::sync::{Arc, Weak};

#[cfg(test)]
use std::sync::{OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};

#[cfg(not(test))]
type Connection<T> = std::cell::OnceCell<T>;
#[cfg(test)]
type Connection<T> = Arc<OnceLock<T>>;

#[cfg(not(test))]
type PolicyMut<'a> = std::cell::RefMut<'a, State>;
#[cfg(test)]
type PolicyMut<'a> = RwLockWriteGuard<'a, State>;

use crate::{
    capture::frame::{ApprovalGeneration, FrameCoverage, FrameMetadata},
    protocol::{AdmissionEpoch, ClockOrigin, MonitorId, QpcTick, SessionTimeUs, ipc::{ForegroundAtReceipt, elevated::VisitBinding}},
};
use crate::session::AdmissionBoundary;

use super::identity::WindowProcess;
use super::super::pipeline::channel;
use crate::devlog::devlog;
use crate::package::revocation::{raw::{Capture, Read, Source}, timeline::Bounds};

const ELEVATED_MAX_AGE_US: i64 = 50_000;
pub(in crate::platform::windows) const ELEVATED_FRAME_WAIT_US: i64 = 250_000;

#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub(in crate::platform::windows) struct FramePolicy {
    // Moved into the buffer before its first hook. The observer and Input
    // borrow it in successive steps of that one Windows message loop.
    #[cfg(not(test))]
    state: std::cell::RefCell<State>,
    // Concurrent fixtures drive the observer independently of the input pump.
    #[cfg(test)]
    state: Arc<RwLock<State>>,
    repair_updates: Connection<channel::Sender<u64>>,
    notifications: super::super::pipeline::Notify,
    evidence: Option<Capture>,
    live: Connection<super::super::live_repair::Handle>,
}

#[derive(Default)]
struct State {
    generation: ApprovalGeneration,
    approval: Option<(WindowProcess, FrameApproval)>,
    // Only media already owned by a bounded pipeline keeps a token alive.
    coverage: Vec<Weak<FrameCoverage>>,
    event_revision: u64,
    repair_revision: u64,
    last_snapshot: Option<(u64, AdmissionEpoch, Option<(u64, SessionTimeUs)>, QpcTick)>,
    bans_changed: bool,
    ban_outputs: Vec<channel::Sender<Arc<BanSnapshot>>>,
    media_outputs: Vec<channel::Sender<MediaSnapshot>>,
    media_bans: Arc<BanSnapshot>,
    foreground_bans: Vec<Prohibition>,
    ordinary_grants: Vec<SessionTimeUs>,
    admission_bans: std::collections::BTreeMap<u64, Vec<Prohibition>>,
    // Source-time lower bounds for the capture/still owner and video slot owner.
    media: Vec<(channel::Receiver<MediaProgress>, MediaProgress)>,
    observer_closed: bool,
}

#[derive(Default, PartialEq)]
struct MediaProgress {
    next: Option<(AdmissionEpoch, SessionTimeUs)>,
    held: Vec<(AdmissionEpoch, Bounds)>,
}

#[derive(Default)]
pub(in crate::platform::windows) struct BanSnapshot {
    foreground: Vec<Prohibition>,
    admissions: std::collections::BTreeMap<u64, Vec<Prohibition>>,
}

pub(in crate::platform::windows) struct MediaBans {
    updates: channel::Receiver<Arc<BanSnapshot>>,
    current: Arc<BanSnapshot>,
}

impl MediaBans {
    pub fn latest(&mut self) -> &BanSnapshot {
        if let Ok(latest) = self.updates.try_recv() { self.current = latest; }
        &self.current
    }
}

#[derive(Clone)]
pub(in crate::platform::windows) struct MediaSnapshot {
    pub revision: u64,
    pub bans: Arc<BanSnapshot>,
    source: Option<(WindowProcess, FrameApproval)>,
}

impl MediaSnapshot {
    pub fn elevated(&self) -> Option<&FrameApproval> {
        self.source.as_ref().map(|(_, grant)| grant).filter(|grant| grant.coverage.is_some())
    }

    /// The still interval at this timestamp, with receipt identity checked for input-triggered work.
    pub fn still_interval(&self, geometry: crate::protocol::GeometryId, capture: crate::protocol::CaptureEpoch,
        epoch: AdmissionEpoch, at: SessionTimeUs, receipt: Option<(ForegroundAtReceipt, Option<VisitBinding>)>,
    ) -> Option<super::super::still_time::Interval> {
        let (window, source) = self.source.as_ref()?;
        let visit = source.elevated_visit();
        if source.epoch != epoch || source.since > at { return None; }
        if let Some((proof, event_visit)) = receipt
            && (window.process != proof.process || visit != event_visit || (visit.is_some() && window.window != proof.window)) {
            return None;
        }
        let point = Bounds { earliest: at, latest: at };
        if self.bans.admissions.get(&epoch.0).is_some_and(|runs| Prohibition::intersects(runs, point)) { return None; }
        let closed = match &source.coverage {
            Some(coverage) => coverage.before().is_some_and(|before| at >= before),
            None => Prohibition::intersects(&self.bans.foreground, point),
        };
        (!closed).then_some(super::super::still_time::Interval { geometry, capture, admission: epoch, elevated_visit: visit })
    }

    /// Source binding for a video position inside the admitted prefix.
    pub fn video_source(&self, epoch: AdmissionEpoch, start: SessionTimeUs, end: SessionTimeUs) -> Option<FrameApproval> {
        let (_, source) = self.source.as_ref()?;
        if end <= start || source.epoch != epoch || start < source.since { return None; }
        let bounds = Bounds { earliest: start, latest: SessionTimeUs(end.0 - 1) };
        if self.bans.admissions.get(&epoch.0).is_some_and(|runs| Prohibition::intersects(runs, bounds))
            || source.coverage.as_ref().and_then(|coverage| coverage.before()).is_some_and(|cut| end > cut) {
            return None;
        }
        Some(source.clone())
    }
}

pub(in crate::platform::windows) struct MediaPolicy {
    progress: channel::Sender<MediaProgress>,
    pub live: Option<super::super::live_repair::Handle>,
    updates: channel::Receiver<MediaSnapshot>,
    current: MediaSnapshot,
}

impl MediaPolicy {
    pub fn media_progress(&self, epoch: AdmissionEpoch, next: SessionTimeUs, held: &mut Vec<(AdmissionEpoch, Bounds)>) {
        self.progress.send(MediaProgress { next: Some((epoch, next)), held: std::mem::take(held) });
    }

    pub fn latest(&mut self) -> &MediaSnapshot {
        if let Ok(update) = self.updates.try_recv() { self.current = update; }
        &self.current
    }
}

impl BanSnapshot {
    pub fn ordinary_prohibited(&self, epoch: AdmissionEpoch, bounds: Bounds) -> bool {
        Prohibition::intersects(&self.foreground, bounds)
            || self.admissions.get(&epoch.0).is_some_and(|runs| Prohibition::intersects(runs, bounds))
    }
}

#[derive(Clone)]
struct Prohibition {
    start: SessionTimeUs,
    end: Option<SessionTimeUs>,
}

impl Prohibition {
    // Union half-open runs, preserving every positive gap.
    fn insert(runs: &mut Vec<Self>, start: SessionTimeUs, end: Option<SessionTimeUs>) -> bool {
        if end.is_some_and(|end| end <= start) { return false; }
        let first = runs.partition_point(|ban| ban.end.is_some_and(|end| end < start));
        if runs.get(first).is_some_and(|ban| ban.start <= start
            && ban.end.is_none_or(|through| end.is_some_and(|end| end <= through))) {
            return false;
        }
        let mut merged = Self { start, end };
        let mut past = first;
        while let Some(ban) = runs.get(past) {
            if merged.end.is_some_and(|end| end < ban.start) { break; }
            merged.start = merged.start.min(ban.start);
            merged.end = merged.end.zip(ban.end).map(|(a, b)| a.max(b));
            past += 1;
        }
        runs.splice(first..past, [merged]);
        true
    }

    fn release(runs: &mut Vec<Self>, at: SessionTimeUs) -> bool {
        if let Some(last) = runs.last_mut() && last.end.is_none() && at >= last.start {
            if last.start == at { runs.pop(); } else { last.end = Some(at); }
            return true;
        }
        false
    }

    fn intersects(runs: &[Self], bounds: Bounds) -> bool {
        let i = runs.partition_point(|ban| ban.end.is_some_and(|end| end <= bounds.earliest));
        runs.get(i).is_some_and(|ban| ban.start <= bounds.latest)
    }
}

impl State {
    // Progress is only needed for trimming. A delayed owner retains extra
    // history and never advances another monitor or the other lane.
    fn receive_progress(&mut self) {
        // Only the policy owner retires history. PNG can outlive every video
        // and capture lane. Without another update, State itself drops it.
        if !self.media.is_empty() && self.media_outputs.iter().all(|tx| tx.is_closed())
            && self.ban_outputs.iter().all(|tx| tx.is_closed())
        {
            self.media.clear();
            self.media_outputs.clear();
            self.ban_outputs.clear();
            self.media_bans = Arc::default();
            self.foreground_bans = Vec::new();
            self.ordinary_grants = Vec::new();
            self.admission_bans.clear();
            self.bans_changed = false;
            return;
        }
        let State { media, foreground_bans, admission_bans, ordinary_grants, bans_changed, .. } = self;
        let mut changed = false;
        for (receive, current) in media.iter_mut() {
            if let Ok(update) = receive.try_recv() && *current != update {
                *current = update;
                changed = true;
            }
        }
        let owners = || media.iter().map(|(_, owner)| owner);
        if !changed || owners().any(|owner| owner.next.is_none()) { return; }
        let trim = |runs: &mut Vec<Prohibition>, scope: Option<u64>| {
            let future = owners().filter_map(|owner| owner.next)
                .filter(|(epoch, _)| scope.is_none_or(|id| id >= epoch.0))
                .map(|(_, next)| next).min();
            let past = future.map_or(runs.len(), |at|
                runs.partition_point(|ban| ban.end.is_some_and(|end| end <= at)));
            let before = runs.len();
            runs.extract_if(..past, |ban| !owners().flat_map(|owner| owner.held.iter()).any(|(epoch, bounds)|
                scope.is_none_or(|id| id == epoch.0) && bounds.latest >= ban.start
                    && ban.end.is_none_or(|end| bounds.earliest < end))).for_each(drop);
            before != runs.len()
        };
        *bans_changed |= trim(foreground_bans, None);
        admission_bans.retain(|scope, runs| {
            *bans_changed |= trim(runs, Some(*scope));
            !runs.is_empty()
        });
        // Only the last grant at/before each query's lower bound can stop a
        // delayed notice before that query. Keep every grant above the first
        // possible future source or slot and the predecessors of held sources.
        let future = owners().filter_map(|owner| owner.next.map(|(_, at)| at)).min().unwrap();
        let past = ordinary_grants.partition_point(|at| *at <= future);
        if past > 1 {
            let mut keep = vec![past - 1];
            for (_, bounds) in owners().flat_map(|owner| owner.held.iter()) {
                if bounds.earliest < future {
                    let end = ordinary_grants[..past].partition_point(|at| *at <= bounds.earliest);
                    if end != 0 { keep.push(end - 1); }
                }
            }
            keep.sort_unstable();
            keep.dedup();
            if keep.len() != past {
                let mut i = 0;
                ordinary_grants.extract_if(..past, |_| {
                    let obsolete = keep.binary_search(&i).is_err();
                    i += 1;
                    obsolete
                }).for_each(drop);
            }
        }
    }

    fn media_snapshot(&self) -> MediaSnapshot {
        MediaSnapshot { revision: self.event_revision, bans: self.media_bans.clone(), source: self.approval.clone() }
    }

    fn ban_snapshot(&self) -> BanSnapshot {
        BanSnapshot { foreground: self.foreground_bans.clone(), admissions: self.admission_bans.clone() }
    }

    fn binding(&self) -> Option<(WindowProcess, ApprovalGeneration)> {
        self.approval.as_ref().map(|(window, grant)| (*window, grant.generation))
    }

    fn prohibit_foreground(&mut self, bounds: Option<Bounds>) {
        let start = bounds.map_or(SessionTimeUs(i64::MIN), |bounds| bounds.earliest);
        let release = bounds.and_then(|bounds| {
            let next = self.ordinary_grants.partition_point(|&at| at <= bounds.latest);
            self.ordinary_grants.get(next).copied()
        });
        self.bans_changed |= Prohibition::insert(&mut self.foreground_bans, start, release);
    }

    fn changed(&mut self) {
        self.event_revision = self.event_revision.saturating_add(1);
        self.repair_revision = self.repair_revision.saturating_add(1);
    }
    /// Replace the approval with a new one under the next generation. When
    /// the generations are exhausted, nothing is approved.
    fn approve(&mut self, window: WindowProcess, approval: impl FnOnce(ApprovalGeneration) -> FrameApproval) {
        self.approval = self.generation.0.checked_add(1).map(|generation| (window, approval(ApprovalGeneration(generation))));
        if let Some((_, approval)) = &self.approval { self.generation = approval.generation; }
    }
}

#[derive(Clone)]
pub(in crate::platform::windows) struct FrameApproval {
    pub generation: ApprovalGeneration,
    epoch: AdmissionEpoch,
    since: SessionTimeUs,
    observed: SessionTimeUs,
    #[cfg(test)]
    certified_before: Option<SessionTimeUs>,
    pub coverage: Option<Arc<FrameCoverage>>,
}

struct PolicyWrite<'a> {
    previous_event: u64,
    previous_repair: u64,
    repair_updates: Option<&'a channel::Sender<u64>>,
    previous_binding: Option<(WindowProcess, ApprovalGeneration)>,
    state: Option<PolicyMut<'a>>,
    notifications: &'a super::super::pipeline::Notify,
}
impl std::ops::Deref for PolicyWrite<'_> {
    type Target = State;
    fn deref(&self) -> &State { self.state.as_ref().expect("policy write guard") }
}
impl std::ops::DerefMut for PolicyWrite<'_> {
    fn deref_mut(&mut self) -> &mut State { self.state.as_mut().expect("policy write guard") }
}
impl Drop for PolicyWrite<'_> {
    fn drop(&mut self) {
        self.receive_progress();
        let binding_changed = self.previous_binding != self.binding();
        let changed = std::mem::take(&mut self.bans_changed);
        if changed {
            let snapshot = Arc::new(self.ban_snapshot());
            self.media_bans = snapshot.clone();
            self.ban_outputs.retain(|output| {
                if output.is_closed() { return false; }
                output.send(snapshot.clone());
                true
            });
        }
        // Each slot sees the visit, revision and all prohibitions from one update.
        if (changed || binding_changed || self.previous_event != self.event_revision) && !self.media_outputs.is_empty() {
            let snapshot = self.media_snapshot();
            self.media_outputs.retain(|output| {
                if output.is_closed() { return false; }
                output.send(snapshot.clone());
                true
            });
        }
        let revision = self.repair_revision;
        if revision != self.previous_repair && let Some(output) = self.repair_updates {
            output.send(revision);
        }
        drop(self.state.take());
        self.notifications.publish(super::super::pipeline::Event::Policy);
    }
}

impl FramePolicy {
    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_with_write(&self, work: impl FnOnce()) {
        let _write = self.write(); work();
    }
    pub fn with_notifications(notifications: super::super::pipeline::Notify) -> Self {
        Self { notifications, ..Self::default() }
    }
    pub fn with_evidence(notifications: super::super::pipeline::Notify, evidence: Capture) -> Self {
        Self { evidence: Some(evidence), ..Self::with_notifications(notifications) }
    }
    pub fn attach_live(&self, handle: super::super::live_repair::Handle) -> bool { self.live.set(handle).is_ok() }
    pub fn live(&self) -> Option<&super::super::live_repair::Handle> { self.live.get() }
    #[cfg(not(test))]
    fn borrow(&self) -> std::cell::Ref<'_, State> { self.state.borrow() }
    #[cfg(test)]
    fn borrow(&self) -> RwLockReadGuard<'_, State> { self.state.read().unwrap_or_else(PoisonError::into_inner) }

    #[cfg(not(test))]
    fn borrow_mut(&self) -> PolicyMut<'_> { self.state.borrow_mut() }
    #[cfg(test)]
    fn borrow_mut(&self) -> PolicyMut<'_> { self.state.write().unwrap_or_else(PoisonError::into_inner) }

    fn write(&self) -> PolicyWrite<'_> {
        let state = self.borrow_mut();
        PolicyWrite { previous_event: state.event_revision, previous_repair: state.repair_revision, repair_updates: self.repair_updates.get(),
            previous_binding: state.binding(), state: Some(state),
            notifications: &self.notifications }
    }

    #[cfg(test)]
    pub fn fixture_bans(&self) -> BanSnapshot {
        self.borrow().ban_snapshot()
    }

    // Each media owner has its own latest-value channel. The immutable
    // interval snapshot is copied once per change, regardless of monitor count.
    pub fn connect_bans(&self, wake: Arc<channel::Wake>) -> MediaBans {
        let mut state = self.borrow_mut();
        let (send, updates) = channel::channel_with_capacity(wake, 1);
        state.ban_outputs.push(send);
        MediaBans { updates, current: Arc::new(state.ban_snapshot()) }
    }

    pub fn connect_monitor(&self, id: MonitorId) -> Option<(MediaPolicy, MediaPolicy)> {
        let video_wake = self.notifications.video_wake(id)?;
        let capture = self.connect_media(self.notifications.capture_wake()?);
        let mut video = self.connect_media(video_wake);
        video.live = self.live().cloned();
        Some((capture, video))
    }

    pub fn connect_media(&self, wake: Arc<channel::Wake>) -> MediaPolicy {
        let mut state = self.borrow_mut();
        let (send, updates) = channel::channel_with_capacity(wake, 1);
        state.media_outputs.push(send);
        let (progress, receive) = channel::channel_with_capacity(Default::default(), 1);
        state.media.push((receive, MediaProgress::default()));
        MediaPolicy { progress, live: None, updates, current: state.media_snapshot() }
    }

    /// The latest revision invalidates every earlier correction decision.
    /// Serialize the initial value with publication so it cannot overwrite a change.
    pub fn connect_repair_revisions(&self, wake: Arc<channel::Wake>) -> Option<channel::Receiver<u64>> {
        let state = self.borrow();
        let (send, receive) = channel::channel_with_capacity(wake, 1);
        self.repair_updates.set(send).ok()?;
        self.repair_updates.get()?.send(state.repair_revision);
        Some(receive)
    }

    #[cfg(test)]
    /// A nonblocking read: `None` when a writer panicked.
    fn read(&self) -> Result<Option<RwLockReadGuard<'_, State>>, ApprovalReadError> {
        match self.state.try_read() {
            Ok(state) => Ok(Some(state)),
            Err(TryLockError::WouldBlock) => Err(ApprovalReadError::Contended),
            Err(TryLockError::Poisoned(_)) => Ok(None),
        }
    }

    pub fn restrict_elevated(&self, visit: VisitBinding, before: QpcTick) {
        let mut state = self.write();
        state.coverage.retain(|coverage| {
            let Some(coverage) = coverage.upgrade() else { return false; };
            if coverage.visit == visit { coverage.restrict(before); }
            true
        });
        if state.approval.as_ref().is_some_and(|(_, approval)| approval.elevated_visit() == Some(visit)) {
            state.approval = None;
        }
    }

    fn notice_bounds(&self, lo: QpcTick, hi: QpcTick) -> Option<Bounds> {
        let clock = self.live()?.attempt_origin()?;
        Bounds::new(clock.time(lo).ok()?, clock.time(hi).ok()?)
    }

    pub fn clear(&self) {
        let at = super::super::clock::qpc().ok();
        let bounds = at.and_then(|q| self.notice_bounds(q, q));
        let mut state = self.write();
        if state.approval.as_ref().is_some_and(|(_, approval)| approval.coverage.is_none()) {
            state.prohibit_foreground(bounds);
            self.evidence_barrier(at);
        }
        state.changed();
        state.approval = None;
    }

    pub fn event_revision(&self) -> u64 { self.borrow().event_revision }
    #[cfg(test)]
    pub fn repair_revision(&self) -> u64 { self.borrow().repair_revision }

    #[cfg(test)]
    pub fn ordinary_prohibited(&self, epoch: AdmissionEpoch, bounds: Bounds) -> bool {
        let state = self.borrow();
        Prohibition::intersects(&state.foreground_bans, bounds)
            || state.admission_bans.get(&epoch.0).is_some_and(|runs| Prohibition::intersects(runs, bounds))
    }

    pub fn foreground_notice(&self, notice: screen_fix_native_observation::events::Notice) {
        use windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND;
        let foreground = notice.event == EVENT_SYSTEM_FOREGROUND;
        let anchor = super::super::clock::message_tick_anchor().ok();
        let bounds = self.evidence.as_ref().and_then(|evidence| anchor.zip(notice.source_tick)
            .and_then(|(anchor, tick)| super::super::clock::message_tick_interval(anchor, evidence.frequency,
                crate::protocol::CoarseTime::windows_message(tick)))
            .and_then(|(lo, hi)| (lo <= notice.receipt).then_some((lo, hi.min(notice.receipt)))));
        let effective = bounds.and_then(|(lo, hi)| self.notice_bounds(lo, hi));
        let proof = foreground.then(|| super::read_window(notice.window)).flatten();
        let mut state = self.write();
        let prohibited = Self::observe_foreground_at(&mut state, proof, notice.thread, effective);
        if let Some(evidence) = &self.evidence {
            evidence.append(notice.receipt, Source::Transition { foreground, prohibited: Some(prohibited),
                source_tick: notice.source_tick, anchor, bounds });
        }
    }

    #[cfg(test)]
    fn observe_foreground_proof(&self, proof: Option<WindowProcess>, thread: u32) {
        Self::observe_foreground_at(&mut self.write(), proof, thread, None);
    }

    fn observe_foreground_at(state: &mut State, proof: Option<WindowProcess>, thread: u32, at: Option<Bounds>) -> bool {
        state.changed();
        if let (Some(bounds), Some((_, grant))) = (at, &state.approval)
            && grant.coverage.is_none() && bounds.latest < grant.since {
            state.prohibit_foreground(at);
            return true;
        }
        if state.approval.as_ref().is_none_or(|(previous, approval)| approval.coverage.is_some()
            || state.event_revision == u64::MAX || !proof.is_some_and(|proof| proof.process == previous.process
                && (thread == 0 || proof.thread.get() == thread))) {
            state.prohibit_foreground(at);
            if state.approval.as_ref().is_some_and(|(_, grant)| grant.coverage.is_none()) {
                state.approval = None;
            }
            return true;
        }
        false
    }

    #[cfg(test)]
    pub fn foreground_unavailable(&self) {
        self.foreground_unavailable_at(None);
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn foreground_unavailable_at(&self, at: Option<SessionTimeUs>) {
        self.unavailable_bounds(at.and_then(|at| Bounds::new(at, at)));
    }

    fn unavailable_bounds(&self, bounds: Option<Bounds>) {
        let mut state = self.write();
        state.prohibit_foreground(bounds);
        state.changed();
        if state.approval.as_ref().is_some_and(|(_, grant)| grant.coverage.is_none()
            && bounds.is_none_or(|b| b.latest >= grant.since)) {
            state.approval = None;
        }
    }

    pub fn foreground_source_lost(&self, span: screen_fix_native_observation::LossSpan) {
        if let Some(evidence) = &self.evidence { evidence.append(span.last, Source::Loss { first: span.first, count: span.count }); }
        let bounds = self.notice_bounds(span.first, span.last);
        self.unavailable_bounds(bounds);
    }

    fn evidence_barrier(&self, at: Option<QpcTick>) {
        if let Some(evidence) = &self.evidence {
            match at {
                Some(at) => evidence.append(at, Source::Barrier),
                None => evidence.recorder.invalidate(),
            }
        }
    }

    pub fn foreground_closed(&self, exit: screen_fix_native_observation::events::ForegroundExit) {
        let received = super::super::clock::qpc().ok();
        let at = received.and_then(|q| self.notice_bounds(q, q));
        let mut state = self.write();
        state.prohibit_foreground(at);
        state.observer_closed = true;
        if exit == screen_fix_native_observation::events::ForegroundExit::Unexpected {
            self.evidence_barrier(received);
        }
        state.changed();
        if state.approval.as_ref().is_some_and(|(_, approval)| approval.coverage.is_none()) { state.approval = None; }
    }


    /// Publish the foreground approval. An ordinary approval is per process
    /// instance: another top-level window of the approved process continues
    /// it under the same generation and `since`. `interrupted` reports a
    /// foreground change that may have left that process: a foreground notice
    /// for another process, a desktop switch or a lost notice. Returns the
    /// transition, if any, for the development log.
    #[cfg(test)]
    pub fn publish(
        &self, window: Option<WindowProcess>, observed: SessionTimeUs, boundary: AdmissionBoundary, interrupted: bool,
    ) -> Option<Transition> {
        self.publish_observation(window, observed, boundary, interrupted, None)
    }

    /// Context supplies checked foreground evidence and the current Input
    /// admission check. A fresh event revision alone cannot arm a stopped/paused source.
    #[cfg(test)]
    pub fn publish_for_source(&self, window: Option<WindowProcess>, observed: SessionTimeUs,
        boundary: AdmissionBoundary, interrupted: bool, revision: u64, source: impl FnOnce(AdmissionEpoch) -> bool,
    ) -> Option<Transition> {
        self.publish_checked(window, observed, boundary, interrupted, Some(revision), source, None)
    }

    pub fn publish_observed_for_source(&self, window: Option<WindowProcess>, read: Read,
        boundary: AdmissionBoundary, interrupted: bool, revision: u64, source: impl FnOnce(AdmissionEpoch) -> bool,
    ) -> Option<Transition> {
        let observed = read.clock.time(read.after).ok()?;
        self.publish_checked(window, observed, boundary, interrupted, Some(revision), source, Some(read))
    }

    #[cfg(test)]
    fn publish_observation(&self, window: Option<WindowProcess>, observed: SessionTimeUs,
        boundary: AdmissionBoundary, interrupted: bool, revision: Option<u64>) -> Option<Transition> {
        self.publish_checked(window, observed, boundary, interrupted, revision, |_| true, None)
    }

    fn publish_checked(&self, window: Option<WindowProcess>, observed: SessionTimeUs,
        boundary: AdmissionBoundary, interrupted: bool, revision: Option<u64>, source: impl FnOnce(AdmissionEpoch) -> bool, read: Option<Read>) -> Option<Transition> {
        let mut state = self.write();
        // A Pause or handoff may have arrived during the native read.
        if !source(boundary.epoch) { return None; }
        let publication = Self::update_ordinary(&mut state, window, observed, boundary, interrupted, revision);
        if publication.is_some() {
            if let Some((_, grant)) = &state.approval {
                let since = grant.since;
                if state.ordinary_grants.last() != Some(&since)
                    && let Err(i) = state.ordinary_grants.binary_search(&since) {
                    state.ordinary_grants.insert(i, since);
                }
                let mut changed = Prohibition::release(&mut state.foreground_bans, observed);
                if let Some(runs) = state.admission_bans.get_mut(&boundary.epoch.0) {
                    changed |= Prohibition::release(runs, observed);
                }
                state.bans_changed |= changed;
            } else {
                let start = read.and_then(|r| r.clock.time(r.before).ok()).unwrap_or(observed);
                let changed = Prohibition::insert(state.admission_bans.entry(boundary.epoch.0).or_default(), start.max(boundary.time), None);
                state.bans_changed |= changed;
            }
        }
        if publication.is_some() && let (Some(evidence), Some(read)) = (&self.evidence, read) {
            let approval = state.approval.as_ref().map(|(_, approval)| approval)
                .filter(|approval| approval.coverage.is_none() && approval.epoch == boundary.epoch);
            let grant = approval.map(|approval| (approval.generation.0, approval.since));
            evidence.append(read.after, Source::Snapshot { read, admission: boundary.epoch.0,
                permission: approval.and_then(|approval| Bounds::new(approval.since, approval.observed)),
                generation: grant.map(|grant| grant.0) });
            // Retain every raw read: a later delayed native event can need it.
            // Only a sequential read of the same semantic grant and native
            // revision is known not to shrink permission. It may expand it;
            // already withdrawn doubtful frames are deliberately not restored.
            let stable = state.last_snapshot.is_some_and(|(revision, epoch, previous, after)|
                revision == state.event_revision && epoch == boundary.epoch && previous == grant && read.before >= after);
            if !stable {
                state.repair_revision = state.repair_revision.saturating_add(1);
            }
            state.last_snapshot = Some((state.event_revision, boundary.epoch, grant, read.after));
        }
        drop(state);
        let publication = publication?;
        publication.log(observed, interrupted);
        publication.transition
    }

    fn update_ordinary(state: &mut State, window: Option<WindowProcess>, observed: SessionTimeUs,
        boundary: AdmissionBoundary, interrupted: bool, revision: Option<u64>) -> Option<OrdinaryPublication> {
        if state.observer_closed || state.event_revision == u64::MAX || revision.is_some_and(|revision| revision != state.event_revision) { return None; }
        let previous = state.approval.as_ref().map(|(previous, _)| *previous);
        if let Some(window) = window {
            if let Some((previous, approval)) = &mut state.approval
                && previous.process == window.process && approval.epoch == boundary.epoch && !interrupted
                && approval.coverage.is_none() && approval.fresh(observed)
            {
                let changed = previous.window != window.window;
                *previous = window;
                approval.observed = observed;
                return Some(OrdinaryPublication { transition: changed.then_some(Transition::Continued),
                    same_process: true, cleared_generation: None,
                    #[cfg(feature = "dev-log")] detail: None });
            }
            #[cfg(feature = "dev-log")]
            let detail = {
                let old = state.approval.as_ref().map(|(_, approval)| approval);
                Some(format!( "action=replace observed_us={} previous_generation={:?} previous_since_us={:?} previous_observed_us={:?} observation_delta_us={:?} max_age_us={} previous_present={} same_process={} same_epoch={} interrupted={} prior_elevated={} fresh={} next_generation={:?}",
                    observed.0, old.map(|a| a.generation.0), old.map(|a| a.since.0), old.map(|a| a.observed.0),
                    old.map(|a| i128::from(observed.0) - i128::from(a.observed.0)), ELEVATED_MAX_AGE_US, old.is_some(),
                    previous.is_some_and(|p| p.process == window.process), old.is_some_and(|a| a.epoch == boundary.epoch),
                    interrupted, old.is_some_and(|a| a.coverage.is_some()), old.is_some_and(|a| a.fresh(observed)),
                    state.generation.0.checked_add(1)))
            };
            state.approve(window, |generation| FrameApproval {
                generation, epoch: boundary.epoch, since: observed.max(boundary.time), observed,
                #[cfg(test)] certified_before: None,
                coverage: None,
            });
            Some(OrdinaryPublication { transition: Some(Transition::Replaced(previous)),
                same_process: previous.is_some_and(|previous| previous.process == window.process),
                cleared_generation: None, #[cfg(feature = "dev-log")] detail })
        } else {
            let cleared_generation = state.approval.as_ref().map(|(_, a)| a.generation.0);
            state.approval = None;
            Some(OrdinaryPublication { transition: previous.map(|previous| Transition::Replaced(Some(previous))),
                same_process: false, cleared_generation, #[cfg(feature = "dev-log")] detail: None })
        }
    }

    pub fn publish_elevated(
        &self, visit: VisitBinding, since: SessionTimeUs, observed: SessionTimeUs,
        certified_before: SessionTimeUs, boundary: AdmissionBoundary, clock: ClockOrigin,
    ) {
        let since = since.max(boundary.time);
        if visit.epoch != boundary.epoch || since > observed || certified_before > observed {
            self.clear();
            return;
        }
        #[cfg(test)]
        let certified_before = certified_before.max(since);
        let mut state = self.write();
        // Invalidate ordinary evidence that was read before the source handoff.
        if state.approval.as_ref().is_some_and(|(_, approval)| approval.coverage.is_none()) { self.evidence_barrier(super::super::clock::qpc().ok()); }
        state.changed();
        let window = WindowProcess::from(visit.foreground);
        if let Some((_, approval)) = &mut state.approval && approval.elevated_visit() == Some(visit)
            && approval.fresh(observed)
        {
            approval.observed = observed;
            #[cfg(test)]
            { approval.certified_before = Some(certified_before); }
            return;
        }
        state.coverage.retain(|coverage| coverage.strong_count() != 0);
        let existing = state.coverage.iter().filter_map(Weak::upgrade).find(|coverage| coverage.visit == visit);
        let coverage = existing.unwrap_or_else(|| {
            let coverage = Arc::new(FrameCoverage::new(visit, clock));
            state.coverage.push(Arc::downgrade(&coverage));
            coverage
        });
        if coverage.before().is_some() {
            state.approval = None;
            return;
        }
        state.approve(window, |generation| FrameApproval {
            generation, epoch: boundary.epoch, since, observed,
            #[cfg(test)] certified_before: Some(certified_before),
            coverage: Some(coverage),
        });
    }

    #[cfg(test)]
    pub fn video_source(&self, epoch: AdmissionEpoch, start: SessionTimeUs, end: SessionTimeUs) -> Option<FrameApproval> {
        self.read().ok().flatten()?.media_snapshot().video_source(epoch, start, end)
    }

    #[cfg(test)]
    pub fn current(&self, epoch: AdmissionEpoch, now: SessionTimeUs) -> Option<FrameApproval> {
        self.try_current(epoch, now).ok().flatten()
    }

    #[cfg(test)]
    pub fn try_current(&self, epoch: AdmissionEpoch, now: SessionTimeUs) -> Result<Option<FrameApproval>, ApprovalReadError> {
        let Some(state) = self.read()? else { return Ok(None) };
        let Some((_, approval)) = state.approval.as_ref().filter(|(_, approval)| approval.epoch == epoch) else {
            return Ok(None);
        };
        if approval.observed > now {
            return Err(ApprovalReadError::NewerThanReceipt);
        }
        Ok(approval.fresh(now).then(|| approval.clone()))
    }
}

/// Return diagnostics to the caller after releasing the local policy borrow.
struct OrdinaryPublication {
    transition: Option<Transition>,
    same_process: bool,
    cleared_generation: Option<u64>,
    #[cfg(feature = "dev-log")]
    detail: Option<String>,
}
impl OrdinaryPublication {
    fn log(&self, observed: SessionTimeUs, interrupted: bool) {
        if let Some(generation) = self.cleared_generation {
            devlog!("approval", "approval cleared: foreground not approved at_us={}", observed.0);
            devlog!("approval_transition", "action=clear reason=foreground_not_approved previous_generation={} observed_us={} interrupted={}", generation, observed.0, interrupted);
        } else if matches!(self.transition, Some(Transition::Replaced(_))) {
            #[cfg(feature = "dev-log")]
            if let Some(detail) = &self.detail { devlog!("approval_transition", "{detail}"); }
            devlog!("approval", "new approval: since_us={} interrupted={} same_process={}", observed.0, interrupted, self.same_process);
        }
    }
}

/// An approval change published by `FramePolicy::publish`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::platform::windows) enum Transition {
    /// Another window of the approved process instance is foreground; the
    /// generation and `since` are kept.
    Continued,
    /// A new generation or a clear; the previously approved window, if any.
    Replaced(Option<WindowProcess>),
}

#[cfg(test)]
#[derive(Debug)]
pub(in crate::platform::windows) enum ApprovalReadError {
    Contended,
    NewerThanReceipt,
}

impl FrameApproval {
    pub fn capture_visit_at(&self, epoch: AdmissionEpoch, source: SessionTimeUs, receipt: SessionTimeUs) -> bool {
        self.epoch == epoch && self.fresh(receipt) && self.since <= source
            && self.coverage.as_ref().is_some_and(|coverage| coverage.before().is_none_or(|before| source < before))
    }

    /// Ordinary admission persists until an event/lifecycle invalidation.
    /// Elevated certificates retain their existing freshness requirement.
    fn fresh(&self, now: SessionTimeUs) -> bool {
        now >= self.observed && (self.coverage.is_none()
            || now.0.saturating_sub(self.observed.0) <= ELEVATED_MAX_AGE_US)
    }

    pub fn elevated_visit(&self) -> Option<VisitBinding> { self.coverage.as_ref().map(|coverage| coverage.visit) }

    pub fn contains_video_frame(&self, frame: &FrameMetadata) -> bool {
        frame.capture_source == crate::package::metadata::SelectedSourceKind::Elevated
            && self.epoch == frame.admission && self.since <= frame.source_t_us
            && self.elevated_visit().is_some_and(|visit| Some(visit) == frame.elevated_visit())
            && frame.covered()
    }

    pub fn owns(&self, frame: &FrameMetadata) -> bool {
        self.epoch == frame.admission && (self.coverage.is_none() || Some(self.generation) == frame.approval_generation)
            && self.elevated_visit() == frame.elevated_visit()
    }

    #[cfg(test)]
    pub fn contains_source(&self, at: SessionTimeUs) -> bool {
        self.since <= at && (self.coverage.is_none() || at <= self.observed) && self.certified_before.is_none_or(|before| at < before)
            && self.coverage.as_ref().and_then(|coverage| coverage.before()).is_none_or(|before| at < before)
    }


}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use crate::protocol::{FocusGeneration, QpcFrequency, WindowId, ipc::ProcessInstance};

    use super::*;

    const BOUNDARY: AdmissionBoundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) };

    #[test]
    fn progress_is_bound_to_the_selected_monitor_and_lane_before_launch() {
        let pipeline = Arc::new(crate::platform::windows::pipeline::Pipeline::new([MonitorId(9), MonitorId(3)].into_iter()));
        let policy = FramePolicy::with_notifications(pipeline.notifier());
        assert!(policy.connect_monitor(MonitorId(1)).is_none());
        let (capture, _video9) = policy.connect_monitor(MonitorId(9)).unwrap();
        let (_capture3, video) = policy.connect_monitor(MonitorId(3)).unwrap();
        let epoch = AdmissionEpoch(1);
        video.media_progress(epoch, SessionTimeUs(40), &mut vec![]);
        capture.media_progress(epoch, SessionTimeUs(10), &mut vec![]);
        drop(policy.write());
        let state = policy.read().unwrap().unwrap();
        let progress: Vec<_> = state.media.iter().map(|(_, lane)| lane.next).collect();
        assert_eq!(progress, [Some((epoch, SessionTimeUs(10))), None, None, Some((epoch, SessionTimeUs(40)))]);
    }

    #[test]
    fn old_sources_pin_only_their_own_runs_and_release_boundaries() {
        let policy = FramePolicy::default();
        let capture = policy.connect_media(Default::default());
        let video = policy.connect_media(Default::default());
        let epoch = AdmissionEpoch(1);
        let t = SessionTimeUs;
        {
            let mut state = policy.write();
            for start in [10, 30, 50] {
                Prohibition::insert(&mut state.foreground_bans, t(start), Some(t(start + 5)));
            }
            state.ordinary_grants = vec![t(5), t(15), t(35), t(55)];
        }
        let point = |at| (epoch, Bounds { earliest: t(at), latest: t(at) });
        policy.fixture_with_write(|| {
            video.media_progress(epoch, t(70), &mut vec![point(32)]);
            video.media_progress(epoch, t(80), &mut vec![point(12)]);
        });
        assert_eq!(policy.read().unwrap().unwrap().foreground_bans.len(), 3);
        policy.fixture_with_write(|| capture.media_progress(epoch, t(80), &mut vec![point(52)]));
        {
            let state = policy.read().unwrap().unwrap();
            assert_eq!(state.foreground_bans.len(), 2);
            assert_eq!(state.ordinary_grants, [t(5), t(35), t(55)]);
        }
        policy.fixture_with_write(|| video.media_progress(epoch, t(80), &mut vec![]));
        assert!(!policy.ordinary_prohibited(epoch, point(12).1));
        assert!(policy.ordinary_prohibited(epoch, point(52).1));
        policy.fixture_with_write(|| capture.media_progress(epoch, t(80), &mut vec![]));
        assert!(policy.read().unwrap().unwrap().foreground_bans.is_empty());
    }

    #[test]
    fn history_survives_video_shutdown_until_png_disconnects() {
        let policy = FramePolicy::default();
        let video = policy.connect_media(Default::default());
        let mut png = policy.connect_bans(Default::default());
        policy.foreground_unavailable_at(Some(SessionTimeUs(10)));
        drop(video);
        policy.publish(Some(window(1, 7)), SessionTimeUs(20), BOUNDARY, false);
        let point = |t| Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) };
        assert!(png.latest().ordinary_prohibited(BOUNDARY.epoch, point(19)));
        assert!(!png.latest().ordinary_prohibited(BOUNDARY.epoch, point(20)));
        let revision = policy.event_revision();
        drop(png);
        drop(policy.write());
        let state = policy.read().unwrap().unwrap();
        assert!(state.media.is_empty() && state.foreground_bans.is_empty());
        assert_eq!(state.event_revision, revision);
    }

    #[test]
    fn png_retains_initial_and_superseding_half_open_bans_without_a_policy_read() {
        let policy = FramePolicy::default();
        let point = |t| Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) };
        policy.foreground_unavailable_at(Some(SessionTimeUs(10)));
        let mut png = policy.connect_bans(Default::default());
        let mut video = policy.connect_media(Default::default());
        let mut capture = policy.connect_bans(Default::default());
        assert!(png.latest().ordinary_prohibited(BOUNDARY.epoch, point(10)));
        policy.publish(Some(window(1, 7)), SessionTimeUs(20), BOUNDARY, false);
        policy.foreground_unavailable_at(Some(SessionTimeUs(30)));
        policy.publish(Some(window(1, 7)), SessionTimeUs(40), BOUNDARY, false);
        policy.fixture_with_write(|| {
            for (at, expected) in [(9, false), (10, true), (19, true), (20, false),
                (29, false), (30, true), (39, true), (40, false)] {
                assert_eq!(video.latest().bans.ordinary_prohibited(BOUNDARY.epoch, point(at)), expected);
                for receiver in [&mut png, &mut capture] {
                    assert_eq!(receiver.latest().ordinary_prohibited(BOUNDARY.epoch, point(at)), expected, "source {at}");
                }
            }
            assert!(png.latest().ordinary_prohibited(BOUNDARY.epoch, Bounds { earliest: SessionTimeUs(29), latest: SessionTimeUs(30) }));
        });
    }

    #[test]
    fn still_receipt_uses_its_local_window_and_cannot_reopen_after_clear() {
        let policy = FramePolicy::default();
        let mut input = policy.connect_media(Default::default());
        let geometry = crate::protocol::GeometryId { monitor: MonitorId(1), epoch: crate::protocol::GeometryEpoch(1) };
        let approved = window(1, 7);
        let receipt = |snapshot: &MediaSnapshot, proof: WindowProcess| {
            let at = ForegroundAtReceipt { window: proof.window, process: proof.process, focus: None };
            snapshot.still_interval(geometry, crate::protocol::CaptureEpoch(1), BOUNDARY.epoch,
                SessionTimeUs(40), Some((at, None))).is_some()
        };
        policy.publish(Some(approved), SessionTimeUs(20), BOUNDARY, false);
        policy.fixture_with_write(|| {
            assert!(receipt(input.latest(), approved));
            assert!(!receipt(input.latest(), window(2, 8)));
        });
        policy.publish(Some(window(2, 8)), SessionTimeUs(30), BOUNDARY, false);
        policy.clear();
        assert!(!receipt(input.latest(), approved));
        assert!(!receipt(input.latest(), window(2, 8)));
    }

    #[test]
    fn delayed_foreground_loss_precedes_the_next_admission_grant() {
        let policy = FramePolicy::default();
        let second = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100) };
        policy.publish(Some(window(1, 7)), SessionTimeUs(10), BOUNDARY, false);
        policy.publish(Some(window(2, 8)), SessionTimeUs(110), second, false);
        policy.foreground_unavailable_at(Some(SessionTimeUs(90)));
        let point = |t| Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) };
        assert!(!policy.ordinary_prohibited(BOUNDARY.epoch, point(89)));
        assert!(policy.ordinary_prohibited(BOUNDARY.epoch, point(90)));
        assert!(policy.ordinary_prohibited(second.epoch, point(109)));
        assert!(!policy.ordinary_prohibited(second.epoch, point(110)));
        assert!(policy.try_current(second.epoch, SessionTimeUs(110)).unwrap().is_some());
    }

    #[test]
    fn late_loss_stops_at_first_subsequent_grant() {
        let policy = FramePolicy::default();
        for (start, pid) in [(10, 7), (40, 8), (70, 9)] {
            policy.publish(Some(window(1, pid)), SessionTimeUs(start), BOUNDARY, false);
        }
        policy.foreground_unavailable_at(Some(SessionTimeUs(25)));
        let prohibited = |t| policy.ordinary_prohibited(BOUNDARY.epoch,
            Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) });
        assert!(!prohibited(24));
        assert!(prohibited(25));
        assert!(prohibited(39));
        assert!(!prohibited(40));
        assert!(!prohibited(69));
        assert!(!prohibited(70));
    }

    fn window(window: u64, pid: u32) -> WindowProcess {
        let pid = NonZeroU32::new(pid).expect("a nonzero pid");
        WindowProcess { window: WindowId(window), process: ProcessInstance { pid, creation_filetime: 5 }, thread: NonZeroU32::MIN }
    }

    fn visit(foreground: WindowProcess) -> VisitBinding {
        VisitBinding {
            epoch: BOUNDARY.epoch, source_generation: NonZeroU64::MIN, grant: NonZeroU64::MIN, witness_revision: 0,
            foreground: foreground.into(), focus_generation: FocusGeneration(1), focus_revision: 0,
            resync_revision: NonZeroU64::MIN,
        }
    }

    /// An elevated approval of `visit` observed at 200 since 100.
    fn publish_elevated(policy: &FramePolicy, visit: VisitBinding) {
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::MIN) };
        policy.publish_elevated(visit, SessionTimeUs(100), SessionTimeUs(200), SessionTimeUs(200), BOUNDARY, clock);
    }

    fn receipt(policy: &FramePolicy, proof: WindowProcess, visit: Option<VisitBinding>, at: i64) -> bool {
        let proof = ForegroundAtReceipt { window: proof.window, process: proof.process, focus: None };
        policy.read().unwrap().unwrap().media_snapshot().still_interval(crate::protocol::GeometryId { monitor: crate::protocol::MonitorId(1), epoch: crate::protocol::GeometryEpoch(1) },
            crate::protocol::CaptureEpoch(1), BOUNDARY.epoch, SessionTimeUs(at), Some((proof, visit))).is_some()
    }

    fn current(policy: &FramePolicy, now: i64) -> Option<(ApprovalGeneration, SessionTimeUs)> {
        policy.current(BOUNDARY.epoch, SessionTimeUs(now)).map(|approval| (approval.generation, approval.since))
    }

    #[test]
    fn another_window_of_the_process_continues_the_approval() {
        let policy = FramePolicy::default();
        assert!(policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false) == Some(Transition::Replaced(None)));
        let first = current(&policy, 100);
        assert!(policy.publish(Some(window(11, 7)), SessionTimeUs(120), BOUNDARY, false) == Some(Transition::Continued));
        assert!(policy.publish(Some(window(10, 7)), SessionTimeUs(140), BOUNDARY, false) == Some(Transition::Continued));
        assert!(policy.publish(Some(window(10, 7)), SessionTimeUs(160), BOUNDARY, false).is_none());
        assert_eq!(current(&policy, 160), first);
        assert_eq!(first, Some((ApprovalGeneration(1), SessionTimeUs(100))));
    }

    #[test]
    fn another_process_starts_a_new_generation() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        let other = window(10, 8);
        assert!(policy.publish(Some(other), SessionTimeUs(120), BOUNDARY, false)
            == Some(Transition::Replaced(Some(window(10, 7)))));
        assert_eq!(current(&policy, 120), Some((ApprovalGeneration(2), SessionTimeUs(120))));
    }

    #[test]
    fn an_interruption_starts_a_new_generation() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        policy.publish(Some(window(11, 7)), SessionTimeUs(120), BOUNDARY, true);
        assert_eq!(current(&policy, 120), Some((ApprovalGeneration(2), SessionTimeUs(120))));
    }

    #[test]
    fn an_unapproved_foreground_clears_the_approval() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        assert!(policy.publish(None, SessionTimeUs(120), BOUNDARY, false) == Some(Transition::Replaced(Some(window(10, 7)))));
        assert_eq!(current(&policy, 120), None);
        policy.publish(Some(window(10, 7)), SessionTimeUs(140), BOUNDARY, false);
        assert_eq!(current(&policy, 140), Some((ApprovalGeneration(2), SessionTimeUs(140))));
    }

    #[test]
    fn another_epoch_starts_a_new_generation() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        let boundary = AdmissionBoundary { epoch: AdmissionEpoch(2), ..BOUNDARY };
        assert!(policy.publish(Some(window(11, 7)), SessionTimeUs(120), boundary, false)
            == Some(Transition::Replaced(Some(window(10, 7)))));
        let approval = policy.current(boundary.epoch, SessionTimeUs(120)).map(|approval| (approval.generation, approval.since));
        assert_eq!(approval, Some((ApprovalGeneration(2), SessionTimeUs(120))));
    }

    #[test]
    fn ordinary_approval_survives_silence_until_an_event_invalidates_it() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        let later = 10_000_000;
        assert_eq!(current(&policy, later), Some((ApprovalGeneration(1), SessionTimeUs(100))));
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(later)).unwrap().contains_source(SessionTimeUs(later)));
        assert!(policy.publish(Some(window(11, 7)), SessionTimeUs(later), BOUNDARY, false) == Some(Transition::Continued));
        assert_eq!(current(&policy, later), Some((ApprovalGeneration(1), SessionTimeUs(100))));
        policy.observe_foreground_proof(Some(window(20, 8)), 0);
        assert_eq!(current(&policy, later), None);
    }

    #[test]
    fn an_elevated_approval_is_not_continued() {
        let policy = FramePolicy::default();
        publish_elevated(&policy, visit(window(10, 7)));
        assert_eq!(current(&policy, 200), Some((ApprovalGeneration(1), SessionTimeUs(100))));
        assert!(policy.publish(Some(window(11, 7)), SessionTimeUs(210), BOUNDARY, false)
            == Some(Transition::Replaced(Some(window(10, 7)))));
        assert_eq!(current(&policy, 210), Some((ApprovalGeneration(2), SessionTimeUs(210))));
    }

    #[test]
    fn a_reused_pid_starts_a_new_generation() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        let reused = window(11, 7);
        let reused = WindowProcess { process: ProcessInstance { creation_filetime: 6, ..reused.process }, ..reused };
        assert!(policy.publish(Some(reused), SessionTimeUs(120), BOUNDARY, false)
            == Some(Transition::Replaced(Some(window(10, 7)))));
        assert_eq!(current(&policy, 120), Some((ApprovalGeneration(2), SessionTimeUs(120))));
    }

    #[test]
    fn an_ordinary_receipt_accepts_another_window_of_the_process() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        assert!(receipt(&policy, window(11, 7), None, 110));
    }

    #[test]
    fn a_receipt_of_another_process_is_refused() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        assert!(!receipt(&policy, window(10, 8), None, 110));
        assert!(!receipt(&policy, window(11, 8), None, 110));
    }

    #[test]
    fn an_elevated_receipt_of_another_window_is_refused() {
        let policy = FramePolicy::default();
        let visit = visit(window(10, 7));
        publish_elevated(&policy, visit);
        assert!(receipt(&policy, window(10, 7), Some(visit), 150));
        assert!(receipt(&policy, window(10, 7), Some(visit), 201));
        assert!(!receipt(&policy, window(11, 7), Some(visit), 150));
    }
    #[test]
    fn event_revision_prevents_a_stale_context_read_from_reopening_approval() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        let revision = policy.event_revision();
        let observer = policy.clone();
        observer.observe_foreground_proof(Some(window(20, 8)), 0);
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(110)).is_none());
        policy.publish_observation(Some(window(10, 7)), SessionTimeUs(120), BOUNDARY, false, Some(revision));
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(120)).is_none());
        policy.publish_observation(Some(window(10, 7)), SessionTimeUs(130), BOUNDARY, false, Some(policy.event_revision()));
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(130)).is_some());
    }

    #[test]
    fn event_sequence_preserves_same_process_but_not_a_foreign_round_trip() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        let generation = policy.current(BOUNDARY.epoch, SessionTimeUs(100)).unwrap().generation;
        policy.observe_foreground_proof(Some(window(11, 7)), 0);
        assert_eq!(policy.current(BOUNDARY.epoch, SessionTimeUs(110)).unwrap().generation, generation);
        policy.observe_foreground_proof(Some(window(20, 8)), 0);
        policy.observe_foreground_proof(Some(window(10, 7)), 0);
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(120)).is_none());
        assert_eq!(policy.event_revision(), 3);
    }

    #[test]
    fn observer_exit_clears_ordinary_permission_in_all_shared_handles() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        policy.clone().foreground_unavailable();
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(110)).is_none());
    }

    #[test]
    fn context_cannot_reopen_after_observer_closes_before_revision_read() {
        let policy = FramePolicy::default();
        policy.publish(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false);
        // The context's running() check preceded closure; its revision read follows.
        policy.clone().foreground_closed(screen_fix_native_observation::events::ForegroundExit::Unexpected);
        let revision = policy.event_revision();
        policy.publish_observation(Some(window(10, 7)), SessionTimeUs(120), BOUNDARY, false, Some(revision));
        assert!(policy.current(BOUNDARY.epoch, SessionTimeUs(120)).is_none());
    }

    fn ordinary_worker() -> (super::super::super::controller::WorkerSession, super::super::super::controller::Receipt) {
        use super::super::super::controller::{Receipt, WorkerSession};
        let worker = WorkerSession::still_fixture(std::env::temp_dir().join("screen-fix-approval-control-fixture"));
        let receipt = Receipt {
            clock: ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::MIN) },
            qpc: QpcTick(0), boundary: BOUNDARY, tick_anchor: None,
        };
        worker.fixture_boundary(receipt, false);
        (worker, receipt)
    }

    #[test]
    fn clear_rejects_context_evidence_read_before_invalidation() {
        let policy = FramePolicy::default();
        let revision = policy.event_revision();
        policy.clear();
        policy.publish_observation(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false, Some(revision));
        assert_eq!(current(&policy, 100), None);
    }

    #[test]
    fn elevated_handoff_rejects_pending_ordinary_evidence() {
        let policy = FramePolicy::default();
        let revision = policy.event_revision();
        let elevated = visit(window(20, 8));
        publish_elevated(&policy, elevated);
        policy.publish_observation(Some(window(10, 7)), SessionTimeUs(210), BOUNDARY, false, Some(revision));
        assert_eq!(policy.current(BOUNDARY.epoch, SessionTimeUs(210)).unwrap().elevated_visit(), Some(elevated));
    }

    #[test]
    fn handoff_blocks_republication_before_pause_even_with_a_fresh_revision() {
        let (worker, _) = ordinary_worker();
        let policy = FramePolicy::default();
        let source = worker.active_source(BOUNDARY.epoch);
        let publish = |at| policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(at),
            BOUNDARY, false, policy.event_revision(), source.clone());
        publish(100);
        assert!(current(&policy, 100).is_some());
        worker.fixture_source_change(BOUNDARY.epoch);
        publish(110);
        assert_eq!(policy.current(BOUNDARY.epoch, SessionTimeUs(110)).unwrap().observed, SessionTimeUs(100));
        policy.clear();
        publish(120);
        assert!(current(&policy, 120).is_none());
        assert!(!receipt(&policy, window(10, 7), None, 120));
    }

    #[test]
    fn ordinary_control_requires_live_source_and_new_resume_epoch() {
        let (worker, open) = ordinary_worker();
        let policy = FramePolicy::default();
        let source = worker.active_source(BOUNDARY.epoch);
        policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false,
            policy.event_revision(), source.clone());
        assert!(current(&policy, 100).is_some());
        assert!(receipt(&policy, window(10, 7), None, 110));
        worker.fixture_boundary(open, true);
        // The last policy remains readable for the existing closing-prefix path.
        assert!(current(&policy, 120).is_some());
        policy.publish_for_source(Some(window(20, 8)), SessionTimeUs(130), BOUNDARY, false,
            policy.event_revision(), source.clone());
        assert_eq!(policy.current(BOUNDARY.epoch, SessionTimeUs(130)).unwrap().observed, SessionTimeUs(100));
        policy.clear();
        policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(130), BOUNDARY, false,
            policy.event_revision(), source.clone());
        assert_eq!(current(&policy, 130), None, "fresh revision is not a new admission");
        let resumed = super::super::super::controller::Receipt {
            boundary: AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(200), ..BOUNDARY }, ..open
        };
        worker.fixture_boundary(resumed, false);
        policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(210), resumed.boundary, false,
            policy.event_revision(), source);
        assert!(policy.current(resumed.boundary.epoch, SessionTimeUs(210)).is_none());
        policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(220), resumed.boundary, false,
            policy.event_revision(), worker.active_source(resumed.boundary.epoch));
        assert!(policy.current(resumed.boundary.epoch, SessionTimeUs(220)).is_some());
        worker.fixture_stop(resumed);
        policy.publish_for_source(Some(window(20, 8)), SessionTimeUs(230), resumed.boundary, false,
            policy.event_revision(), worker.active_source(resumed.boundary.epoch));
        assert_eq!(policy.current(resumed.boundary.epoch, SessionTimeUs(230)).unwrap().observed, SessionTimeUs(220));
    }

    #[test]
    fn stop_between_evidence_check_and_publication_cannot_admit() {
        let (worker, open) = ordinary_worker();
        let policy = FramePolicy::default();
        let source = worker.active_source(BOUNDARY.epoch);
        assert!(source(BOUNDARY.epoch));
        // Inject Stop at the publication seam, after the initial live check.
        worker.fixture_stop(open);
        policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false,
            policy.event_revision(), source);
        assert_eq!(current(&policy, 100), None);
        assert!(!receipt(&policy, window(10, 7), None, 100));
    }

    #[test]
    fn ordinary_approval_does_not_keep_controller_alive() {
        let (worker, _) = ordinary_worker();
        let policy = FramePolicy::default();
        let source = worker.active_source(BOUNDARY.epoch);
        drop(worker);
        policy.publish_for_source(Some(window(10, 7)), SessionTimeUs(100), BOUNDARY, false,
            policy.event_revision(), source);
        assert_eq!(current(&policy, 110), None);
    }

}
