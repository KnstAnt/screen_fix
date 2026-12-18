//! The context owner publishes only a bounded foreground admission interval.
//! Capture and video take nonblocking copies without querying a window.

use std::sync::Arc;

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
    capture::frame::{ApprovalGeneration, FrameMetadata},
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
    notifications: super::super::pipeline::Notify,
    evidence: Option<Capture>,
    live: Connection<super::super::live_repair::Handle>,
}

#[derive(Default)]
struct State {
    // Owned by the buffer's message loop. Notices keep their original ticks.
    origin: Option<ClockOrigin>,
    generation: ApprovalGeneration,
    approval: Option<(WindowProcess, FrameApproval)>,
    event_revision: u64,
    bans_changed: bool,
    settled_trimmed: Option<SessionTimeUs>,
    ban_outputs: Vec<channel::Sender<Arc<BanSnapshot>>>,
    media_outputs: Vec<channel::Sender<MediaSnapshot>>,
    media_bans: Arc<BanSnapshot>,
    foreground_bans: Vec<Prohibition>,
    grants: Vec<SessionTimeUs>,
    admission_bans: std::collections::BTreeMap<u64, Vec<Prohibition>>,
    // Source-time lower bounds for the capture/still owner and video slot owner.
    media: Vec<(ProgressSource, MediaProgress)>,
    observer_closed: bool,
}

enum ProgressSource {
    Stills(MonitorId),
    Video(channel::Receiver<MediaProgress>),
}

#[derive(Default, PartialEq)]
pub(in crate::platform::windows) struct MediaProgress {
    next: Option<(AdmissionEpoch, SessionTimeUs)>,
    held: Vec<(AdmissionEpoch, Bounds)>,
}

#[derive(Default)]
pub(in crate::platform::windows) struct BanSnapshot {
    pub(in crate::platform::windows) settled_trimmed: Option<SessionTimeUs>,
    foreground: Vec<Prohibition>,
    admissions: std::collections::BTreeMap<u64, Vec<Prohibition>>,
}

pub(in crate::platform::windows) struct MediaBans {
    updates: channel::Receiver<Arc<BanSnapshot>>,
    current: Arc<BanSnapshot>,
}

#[cfg(feature = "dev-log")]
impl Drop for MediaBans {
    fn drop(&mut self) {
        crate::devlog::devlog!("fifo", "media_bans={:?}", self.updates.counts());
    }
}

impl MediaBans {
    pub fn current(&self) -> &BanSnapshot { &self.current }
    pub fn snapshot(&self) -> &Arc<BanSnapshot> { &self.current }

    pub fn latest(&mut self) -> &BanSnapshot {
        if let Ok(latest) = self.updates.try_recv() { self.current = latest; }
        &self.current
    }
}

#[derive(Clone)]
pub(in crate::platform::windows) struct MediaSnapshot {
    #[cfg(test)]
    pub revision: u64,
    pub bans: Arc<BanSnapshot>,
    source: Option<(WindowProcess, FrameApproval)>,
}

impl MediaSnapshot {
    pub fn elevated(&self) -> Option<&FrameApproval> {
        self.source.as_ref().map(|(_, grant)| grant).filter(|grant| grant.visit.is_some())
    }

    /// Ordinary actions already carry the matching receipt proof from complete_action.
    pub fn action_interval(&self, geometry: crate::protocol::GeometryId, capture: crate::protocol::CaptureEpoch,
        epoch: AdmissionEpoch, at: SessionTimeUs, proof: ForegroundAtReceipt, visit: Option<VisitBinding>,
    ) -> Option<super::super::still_time::Interval> {
        if visit.is_some() {
            return self.still_interval(geometry, capture, epoch, at, Some((proof, visit)));
        }
        (!self.bans.prohibited(epoch, Bounds { earliest: at, latest: at }))
            .then_some(super::super::still_time::Interval { geometry, capture, admission: epoch, elevated: false })
    }

    pub fn action_selection(&self, geometry: crate::protocol::GeometryId, capture: crate::protocol::CaptureEpoch,
        epoch: AdmissionEpoch, at: SessionTimeUs, proof: Option<ForegroundAtReceipt>, visit: Option<VisitBinding>,
        raw_click: bool,
    ) -> Option<(super::super::still_time::Interval, Option<Bounds>)> {
        let proof = proof?;
        let interval = |time| self.action_interval(geometry, capture, epoch, time, proof, visit);
        if let Some(normal) = interval(at) { return Some((normal, None)); }
        if !raw_click || visit.is_some() { return None; }
        let window = self.bans.preaction_window(epoch, at)?;
        Some((interval(window.latest)?, Some(window)))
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
        let closed = self.bans.prohibited(epoch, Bounds { earliest: at, latest: at });
        (!closed).then_some(super::super::still_time::Interval { geometry, capture, admission: epoch, elevated: visit.is_some() })
    }

    #[cfg(test)]
    /// Fixture inspection of the current intake binding only.
    pub fn video_source(&self, epoch: AdmissionEpoch, start: SessionTimeUs, end: SessionTimeUs) -> Option<FrameApproval> {
        let (_, source) = self.source.as_ref()?;
        if end <= start || source.epoch != epoch || start < source.since { return None; }
        let bounds = Bounds { earliest: start, latest: SessionTimeUs(end.0 - 1) };
        if self.bans.prohibited(epoch, bounds) {
            return None;
        }
        Some(source.clone())
    }
}

pub(in crate::platform::windows) struct MediaPolicy {
    progress: Option<channel::Sender<MediaProgress>>,
    pub live: Option<super::super::live_repair::Handle>,
    updates: channel::Receiver<MediaSnapshot>,
    current: MediaSnapshot,
}

#[cfg(feature = "dev-log")]
impl Drop for MediaPolicy {
    fn drop(&mut self) {
        crate::devlog::devlog!("fifo", "media_policy={:?} media_progress={:?}", self.updates.counts(), self.progress.as_ref().map(|progress| progress.counts()));
    }
}

impl MediaPolicy {
    pub fn video_progress(&self, epoch: AdmissionEpoch, next: SessionTimeUs, held: Vec<(AdmissionEpoch, Bounds)>)
        -> (channel::Sender<MediaProgress>, MediaProgress) {
        (self.progress.as_ref().expect("video progress").clone(), MediaProgress { next: Some((epoch, next)), held })
    }

    #[cfg(test)]
    pub fn media_progress(&self, epoch: AdmissionEpoch, next: SessionTimeUs, held: Vec<(AdmissionEpoch, Bounds)>) {
        self.progress.as_ref().unwrap().send(MediaProgress { next: Some((epoch, next)), held });
    }

    pub fn latest(&mut self) -> &MediaSnapshot {
        if let Ok(update) = self.updates.try_recv() { self.current = update; }
        // The last queued snapshot can carry bans, but cannot renew a closed source.
        if self.updates.is_drained() { self.current.source = None; }
        &self.current
    }
}

impl BanSnapshot {
    /// Last completed interruption at an already admitted instant. Runs
    /// are ordered, disjoint and half-open. A later ban cannot move this edge.
    pub(in crate::platform::windows) fn settled_resume(&self, epoch: AdmissionEpoch, at: SessionTimeUs) -> Option<SessionTimeUs> {
        let last = |runs: &[Prohibition]| {
            let i = runs.partition_point(|ban| ban.end.is_some_and(|end| end <= at));
            runs.get(i.checked_sub(1)?)?.end
        };
        last(&self.foreground).max(self.admissions.get(&epoch.0).and_then(|runs| last(runs)))
    }

    /// Inclusive source range immediately preceding the foreground run at the action.
    pub fn preaction_window(&self, epoch: AdmissionEpoch, at: SessionTimeUs) -> Option<Bounds> {
        let i = self.foreground.partition_point(|ban| ban.end.is_some_and(|end| end <= at));
        let ban = self.foreground.get(i)?;
        if !ban.foreground_change || ban.start > at { return None; }
        let latest = SessionTimeUs(ban.start.0.checked_sub(1)?);
        let mut earliest = i.checked_sub(1).and_then(|j| self.foreground[j].end).unwrap_or(SessionTimeUs(i64::MIN));
        if let Some(runs) = self.admissions.get(&epoch.0) {
            let j = runs.partition_point(|r| r.end.is_some_and(|end| end <= latest));
            if runs.get(j).is_some_and(|r| r.start <= at) { return None; }
            if j > 0 { earliest = earliest.max(runs[j - 1].end?); }
        }
        Bounds::new(earliest, latest)
    }

    pub fn rejects(&self, frame: &FrameMetadata) -> bool {
        let (epoch, bounds) = frame.retained_source();
        self.prohibited(epoch, bounds)
    }

    // Called only for an open restriction in the same pre-copy snapshot.
    #[cfg(feature = "dev-log")]
    pub(in crate::platform::windows) fn open_sources(&self, epoch: AdmissionEpoch, bounds: Bounds) -> (bool, bool) {
        let covers = |ban: &Prohibition| ban.end.is_none() && ban.start <= bounds.latest;
        (self.foreground.last().is_some_and(covers),
            self.admissions.get(&epoch.0).and_then(|runs| runs.last()).is_some_and(covers))
    }

    pub fn closed_prohibition(&self, epoch: AdmissionEpoch, bounds: Bounds) -> bool {
        // Only the final run can be open. Its end may still move before this source.
        let intersects = |runs: &[Prohibition]| {
            let closed = match runs.split_last() {
                Some((last, rest)) if last.end.is_none() => rest,
                _ => runs,
            };
            Prohibition::intersects(closed, bounds)
        };
        intersects(&self.foreground) || self.admissions.get(&epoch.0).is_some_and(|runs| intersects(runs))
    }

    pub fn prohibited(&self, epoch: AdmissionEpoch, bounds: Bounds) -> bool {
        Prohibition::intersects(&self.foreground, bounds)
            || self.admissions.get(&epoch.0).is_some_and(|runs| Prohibition::intersects(runs, bounds))
    }
}

#[derive(Clone)]
struct Prohibition {
    // False for loss, desktop changes, unknown time and mixed runs.
    foreground_change: bool,
    start: SessionTimeUs,
    end: Option<SessionTimeUs>,
}

impl Prohibition {
    // Union half-open runs, preserving every positive gap.
    fn insert(runs: &mut Vec<Self>, start: SessionTimeUs, end: Option<SessionTimeUs>) -> bool {
        Self::insert_with_cause(runs, start, end, false)
    }

    fn insert_with_cause(runs: &mut Vec<Self>, start: SessionTimeUs, end: Option<SessionTimeUs>,
        foreground_change: bool) -> bool {
        if end.is_some_and(|end| end <= start) { return false; }
        let first = runs.partition_point(|ban| ban.end.is_some_and(|end| end < start));
        if runs.get(first).is_some_and(|ban| ban.start <= start
            && ban.end.is_none_or(|through| end.is_some_and(|end| end <= through))) {
            if !foreground_change && runs[first].foreground_change {
                runs[first].foreground_change = false;
                return true;
            }
            return false;
        }
        let mut merged = Self { start, end, foreground_change };
        let mut past = first;
        while let Some(ban) = runs.get(past) {
            if merged.end.is_some_and(|end| end < ban.start) { break; }
            merged.foreground_change &= ban.foreground_change;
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
    fn receive_progress(&mut self, mut changed: bool) {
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
            self.grants = Vec::new();
            self.admission_bans.clear();
            self.bans_changed = false;
            return;
        }
        let sweeping = !self.ban_outputs.is_empty() && self.media.iter().any(|(s, _)| matches!(s, ProgressSource::Stills(_)));
        let State { media, foreground_bans, admission_bans, grants, bans_changed, settled_trimmed, .. } = self;
        for (source, current) in media.iter_mut() {
            let ProgressSource::Video(receive) = source else { continue };
            let update = receive.try_recv().ok();
            if let Some(update) = update && *current != update {
                *current = update;
                changed = true;
            }
        }
        let owners = || media.iter().map(|(_, owner)| owner);
        if !changed || owners().any(|owner| owner.next.is_none()) { return; }
        // Keep the 60 s maturity period, the next cleanup pass, and one
        // missed pass. No time-based inference when an older ban was pruned.
        let Some(next_source) = owners().filter_map(|owner| owner.next.map(|(_, at)| at)).min() else { return };
        let sweep_floor = sweeping.then(|| {
            use super::super::live_repair::{REVOCATION_WINDOW, CLEANUP_INTERVAL};
            let retained = (REVOCATION_WINDOW + 2 * CLEANUP_INTERVAL).as_micros() as i64;
            SessionTimeUs(next_source.0.saturating_sub(retained + super::super::stills::SETTLED_QUIET_US))
        });
        let mut trim = |runs: &mut Vec<Prohibition>, scope: Option<u64>| {
            let future = owners().filter_map(|owner| owner.next)
                .filter(|(epoch, _)| scope.is_none_or(|id| id >= epoch.0))
                .map(|(_, next)| next).min();
            // An open ban from an obsolete admission cannot be released by a
            // later epoch. Retire it when its start leaves the retained range.
            let obsolete = future.is_none();
            let future = future.into_iter().chain(sweep_floor).min();
            let past = future.map_or(runs.len(), |at|
                runs.partition_point(|ban| ban.end.map_or(obsolete && ban.start <= at, |end| end <= at)));
            let before = runs.len();
            runs.extract_if(..past, |ban| !owners().flat_map(|owner| owner.held.iter()).any(|(epoch, bounds)|
                scope.is_none_or(|id| id == epoch.0) && bounds.latest >= ban.start
                    && ban.end.is_none_or(|end| bounds.earliest < end))).for_each(|ban| {
                        *settled_trimmed = (*settled_trimmed).max(Some(ban.end.unwrap_or(next_source)));
                    });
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
        let future = sweep_floor.unwrap_or(next_source);
        let past = grants.partition_point(|at| *at <= future);
        if past > 1 {
            let mut keep = vec![past - 1];
            for (_, bounds) in owners().flat_map(|owner| owner.held.iter()) {
                if bounds.earliest < future {
                    let end = grants[..past].partition_point(|at| *at <= bounds.earliest);
                    if end != 0 { keep.push(end - 1); }
                }
            }
            keep.sort_unstable();
            keep.dedup();
            if keep.len() != past {
                let mut i = 0;
                grants.extract_if(..past, |_| {
                    let obsolete = keep.binary_search(&i).is_err();
                    i += 1;
                    obsolete
                }).for_each(drop);
            }
        }
    }

    fn media_snapshot(&self) -> MediaSnapshot {
        MediaSnapshot { #[cfg(test)] revision: self.event_revision, bans: self.media_bans.clone(), source: self.approval.clone() }
    }

    fn ban_snapshot(&self) -> BanSnapshot {
        BanSnapshot { settled_trimmed: self.settled_trimmed, foreground: self.foreground_bans.clone(), admissions: self.admission_bans.clone() }
    }

    fn binding(&self) -> Option<(WindowProcess, ApprovalGeneration, Option<SessionTimeUs>)> {
        self.approval.as_ref().map(|(window, grant)| (*window, grant.generation, grant.visit.map(|_| grant.observed)))
    }

    fn grant(&mut self, since: SessionTimeUs) {
        if self.grants.last() != Some(&since) && let Err(i) = self.grants.binary_search(&since) {
            self.grants.insert(i, since);
        }
    }

    fn prohibit_foreground(&mut self, bounds: Option<Bounds>) {
        self.prohibit_foreground_with_cause(bounds, false);
    }

    fn prohibit_foreground_with_cause(&mut self, bounds: Option<Bounds>, foreground_change: bool) {
        let start = bounds.map_or(SessionTimeUs(i64::MIN), |bounds| bounds.earliest);
        let release = bounds.and_then(|bounds| {
            let next = self.grants.partition_point(|&at| at <= bounds.latest);
            self.grants.get(next).copied()
        });
        self.bans_changed |= Prohibition::insert_with_cause(&mut self.foreground_bans, start, release,
            foreground_change && bounds.is_some());
    }

    fn changed(&mut self) {
        self.event_revision = self.event_revision.saturating_add(1);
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
    pub visit: Option<VisitBinding>,
}

struct PolicyWrite<'a> {
    previous_binding: Option<(WindowProcess, ApprovalGeneration, Option<SessionTimeUs>)>,
    state: PolicyMut<'a>,
}
impl std::ops::Deref for PolicyWrite<'_> {
    type Target = State;
    fn deref(&self) -> &State { &self.state }
}
impl std::ops::DerefMut for PolicyWrite<'_> {
    fn deref_mut(&mut self) -> &mut State { &mut self.state }
}
impl Drop for PolicyWrite<'_> {
    fn drop(&mut self) {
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
        // Each slot sees the visit and prohibitions from the same update.
        if (changed || binding_changed) && !self.media_outputs.is_empty() {
            let snapshot = self.media_snapshot();
            self.media_outputs.retain(|output| {
                if output.is_closed() { return false; }
                output.send(snapshot.clone());
                true
            });
        }
    }
}

impl FramePolicy {
    pub fn still_progress(&self, id: MonitorId, epoch: AdmissionEpoch, next: SessionTimeUs,
        fill: impl FnOnce(&mut Vec<(AdmissionEpoch, Bounds)>)) {
        let state = self.borrow_mut();
        let mut write = PolicyWrite { previous_binding: state.binding(), state };
        let Some((_, progress)) = write.media.iter_mut()
            .find(|(source, _)| matches!(source, ProgressSource::Stills(monitor) if *monitor == id)) else { return };
        // WGC supplies exact source times. Distinct presentations can round
        // to the same microsecond. The current frontier already protects that
        // instant. Releases can only shorten the held set until it advances.
        if progress.next == Some((epoch, next)) { return; }
        progress.next = Some((epoch, next));
        progress.held.clear();
        fill(&mut progress.held);
        write.receive_progress(true);
    }

    pub fn still_snapshot(&self) -> MediaSnapshot { self.borrow().media_snapshot() }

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
        let mut state = self.borrow_mut();
        // Retire old intervals before inserting the event being published.
        state.receive_progress(false);
        PolicyWrite { previous_binding: state.binding(), state }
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
        MediaBans { updates, current: state.media_bans.clone() }
    }

    pub fn connect_monitor(&self, id: MonitorId) -> Option<(MediaPolicy, MediaPolicy)> {
        let video_wake = self.notifications.video_wake(id)?;
        let capture = {
            let mut state = self.borrow_mut();
            let (send, updates) = channel::channel_with_capacity(self.notifications.capture_wake()?, 1);
            state.media_outputs.push(send);
            state.media.push((ProgressSource::Stills(id), MediaProgress::default()));
            MediaPolicy { progress: None, live: None, updates, current: state.media_snapshot() }
        };
        let mut video = self.connect_media(video_wake);
        video.live = self.live().cloned();
        Some((capture, video))
    }

    pub fn connect_media(&self, wake: Arc<channel::Wake>) -> MediaPolicy {
        let mut state = self.borrow_mut();
        let (send, updates) = channel::channel_with_capacity(wake, 1);
        state.media_outputs.push(send);
        let (progress, receive) = channel::channel_with_capacity(Default::default(), 1);
        state.media.push((ProgressSource::Video(receive), MediaProgress::default()));
        MediaPolicy { progress: Some(progress), live: None, updates, current: state.media_snapshot() }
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
        let received = self.evidence.as_ref().map(|_| super::super::clock::qpc());
        let mut state = self.write();
        if let (Some(evidence), Some(received)) = (&self.evidence, received) {
            match received {
                Ok(received) => evidence.append(received, Source::Boundary { admission: visit.epoch.0, at: before, allowed: false }),
                Err(_) => evidence.recorder.invalidate(),
            }
        }
        let start = state.origin.and_then(|clock| clock.time(before).ok()).unwrap_or(SessionTimeUs(i64::MIN));
        // A late cut cannot cross a later opening, even after a source handoff.
        let end = state.grants.get(state.grants.partition_point(|&at| at <= start)).copied();
        let changed = Prohibition::insert(state.admission_bans.entry(visit.epoch.0).or_default(), start, end);
        state.bans_changed |= changed;
        state.changed();
        if state.approval.as_ref().is_some_and(|(_, grant)| grant.epoch == visit.epoch
            && grant.since <= start && end.is_none_or(|until| grant.observed < until)) {
            state.approval = None;
        }
    }

    pub(in crate::platform::windows) fn bind_origin(&self, clock: ClockOrigin) {
        self.borrow_mut().origin.get_or_insert(clock);
    }

    pub(in crate::platform::windows) fn origin(&self) -> Option<ClockOrigin> {
        self.borrow().origin
    }

    fn notice_bounds(&self, lo: QpcTick, hi: QpcTick) -> Option<Bounds> {
        self.live()?;
        let clock = self.origin()?;
        Bounds::new(clock.time(lo).ok()?, clock.time(hi).ok()?)
    }

    pub fn clear(&self) {
        let at = super::super::clock::qpc().ok();
        let bounds = at.and_then(|q| self.notice_bounds(q, q));
        let mut state = self.write();
        if state.approval.as_ref().is_some_and(|(_, approval)| approval.visit.is_none()) {
            state.prohibit_foreground(bounds);
            self.evidence_barrier(at);
        }
        state.changed();
        state.approval = None;
    }

    pub fn event_revision(&self) -> u64 { self.borrow().event_revision }

    #[cfg(test)]
    pub fn prohibited(&self, epoch: AdmissionEpoch, bounds: Bounds) -> bool {
        let state = self.borrow();
        Prohibition::intersects(&state.foreground_bans, bounds)
            || state.admission_bans.get(&epoch.0).is_some_and(|runs| Prohibition::intersects(runs, bounds))
    }

    pub fn foreground_notice(&self, notice: &mut screen_fix_native_observation::events::Notice) {
        use windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND;
        let foreground = notice.event == EVENT_SYSTEM_FOREGROUND;
        let anchor = super::super::clock::message_tick_anchor().ok();
        let interval = self.evidence.as_ref().and_then(|evidence|
            super::project_notice(*notice, anchor, evidence.frequency));
        notice.timing = Some(crate::protocol::ipc::elevated::WindowTiming { anchor, interval });
        let bounds = interval.and_then(|(lo, hi)| (lo <= notice.receipt).then_some((lo, hi.min(notice.receipt))));
        let effective = bounds.and_then(|(lo, hi)| self.notice_bounds(lo, hi));
        let proof = foreground.then(|| super::read_window(notice.window)).flatten();
        let mut state = self.write();
        let prohibited = Self::observe_foreground_at(&mut state, proof, notice.thread, effective, foreground);
        if let Some(evidence) = &self.evidence {
            evidence.append(notice.receipt, Source::Transition { foreground, prohibited: Some(prohibited),
                source_tick: notice.source_tick, anchor, bounds });
        }
        #[cfg(feature = "dev-log")]
        {
            // Publish first. Report the exact interval used above without sampling a new anchor.
            let origin = state.origin;
            drop(state);
            let callback = origin.and_then(|clock| clock.time(notice.receipt).ok()).map(|at| at.0);
            devlog!("foreground_boundary",
                "stage=policy foreground={} callback_us={:?} effective_us={:?} prohibited={}",
                foreground, callback, effective.map(|b| (b.earliest.0, b.latest.0)), prohibited);
        }
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn observe_foreground_proof(&self, proof: Option<WindowProcess>, thread: u32) {
        Self::observe_foreground_at(&mut self.write(), proof, thread, None, false);
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture_foreground_change(&self, at: SessionTimeUs) {
        Self::observe_foreground_at(&mut self.write(), None, 0, Bounds::new(at, at), true);
    }

    fn observe_foreground_at(state: &mut State, proof: Option<WindowProcess>, thread: u32,
        at: Option<Bounds>, foreground_change: bool) -> bool {
        state.changed();
        if let (Some(bounds), Some((_, grant))) = (at, &state.approval)
            && grant.visit.is_none() && bounds.latest < grant.since {
            state.prohibit_foreground_with_cause(at, foreground_change);
            return true;
        }
        if state.approval.as_ref().is_none_or(|(previous, approval)| approval.visit.is_some()
            || state.event_revision == u64::MAX || !proof.is_some_and(|proof| proof.process == previous.process
                && (thread == 0 || proof.thread.get() == thread))) {
            state.prohibit_foreground_with_cause(at, foreground_change);
            if state.approval.as_ref().is_some_and(|(_, grant)| grant.visit.is_none()) {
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
        if state.approval.as_ref().is_some_and(|(_, grant)| grant.visit.is_none()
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
        if state.approval.as_ref().is_some_and(|(_, approval)| approval.visit.is_none()) { state.approval = None; }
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
                state.grant(since);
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
                .filter(|approval| approval.visit.is_none() && approval.epoch == boundary.epoch);
            evidence.append(read.after, Source::Snapshot { read, admission: boundary.epoch.0,
                permission: approval.and_then(|approval| Bounds::new(approval.since, approval.observed)),
                generation: approval.map(|grant| grant.generation.0) });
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
                && approval.visit.is_none() && approval.fresh(observed)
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
                    interrupted, old.is_some_and(|a| a.visit.is_some()), old.is_some_and(|a| a.fresh(observed)),
                    state.generation.0.checked_add(1)))
            };
            state.approve(window, |generation| FrameApproval {
                generation, epoch: boundary.epoch, since: observed.max(boundary.time), observed,
                #[cfg(test)] certified_before: None,
                visit: None,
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
        &self, visit: VisitBinding, opening: QpcTick, received: QpcTick,
        certified_before: SessionTimeUs, boundary: AdmissionBoundary, clock: ClockOrigin,
    ) {
        let at = opening.max(boundary.qpc);
        let (Ok(since), Ok(observed)) = (clock.time(at), clock.time(received)) else {
            self.clear();
            return;
        };
        if visit.epoch != boundary.epoch || at > received || certified_before > observed {
            self.clear();
            return;
        }
        #[cfg(test)]
        let certified_before = certified_before.max(since);
        let mut state = self.write();
        state.origin.get_or_insert(clock);
        // Source handoff closes the old admission. A receipt-time attempt
        // barrier here would also revoke the newly opened admission.
        state.changed();
        let window = WindowProcess::from(visit.foreground);
        if state.approval.as_ref().is_some_and(|(_, grant)| grant.epoch == visit.epoch && grant.visit.is_some()
            && grant.since > since) { return; }
        if let Some((_, approval)) = &mut state.approval && approval.elevated_visit() == Some(visit)
            && approval.fresh(observed)
        {
            approval.observed = observed;
            #[cfg(test)]
            { approval.certified_before = Some(certified_before); }
            return;
        }
        // A repeated opening cannot override a newer cut. An opening at
        // exactly the disputed tick leaves the source unproved.
        if state.admission_bans.get(&visit.epoch.0).is_some_and(|runs|
            runs.iter().any(|ban| since <= ban.start && ban.start <= observed
                && ban.end.is_none_or(|until| observed < until))) {
            return;
        }
        state.approve(window, |generation| FrameApproval {
            generation, epoch: boundary.epoch, since, observed,
            #[cfg(test)] certified_before: Some(certified_before),
            visit: Some(visit),
        });
        if state.approval.is_none() { return; }
        state.grant(since);
        let mut changed = Prohibition::release(&mut state.foreground_bans, since);
        if let Some(runs) = state.admission_bans.get_mut(&visit.epoch.0) {
            changed |= Prohibition::release(runs, since);
        }
        state.bans_changed |= changed;
        if let Some(evidence) = &self.evidence {
            evidence.append(received, Source::Boundary { admission: visit.epoch.0, at, allowed: true });
        }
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
            && self.visit.is_some()
    }

    /// Ordinary admission persists until an event/lifecycle invalidation.
    /// Elevated certificates retain their existing freshness requirement.
    fn fresh(&self, now: SessionTimeUs) -> bool {
        now >= self.observed && (self.visit.is_none()
            || now.0.saturating_sub(self.observed.0) <= ELEVATED_MAX_AGE_US)
    }

    pub fn elevated_visit(&self) -> Option<VisitBinding> { self.visit }

    #[cfg(test)]
    pub fn contains_source(&self, at: SessionTimeUs) -> bool {
        self.since <= at && (self.visit.is_none() || at <= self.observed) && self.certified_before.is_none_or(|before| at < before)
    }


}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use crate::protocol::{FocusGeneration, QpcFrequency, WindowId, ipc::ProcessInstance};

    use super::*;

    const BOUNDARY: AdmissionBoundary = AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) };

    #[test]
    fn buffer_origin_belongs_to_one_attempt_and_preserves_early_ticks() {
        let first = FramePolicy::default();
        assert_eq!(first.origin(), None);
        let clock = ClockOrigin { origin_qpc: QpcTick(80), qpc_frequency: QpcFrequency(NonZeroU64::new(2_000_000).unwrap()) };
        let later = ClockOrigin { origin_qpc: QpcTick(180), ..clock };
        first.bind_origin(clock);
        first.bind_origin(later);
        assert_eq!(first.origin().unwrap().time(QpcTick(40)).unwrap(), SessionTimeUs(-20));
        let next = FramePolicy::default();
        assert_eq!(next.origin(), None);
        next.bind_origin(later);
        assert_eq!(next.origin().unwrap().time(QpcTick(40)).unwrap(), SessionTimeUs(-70));
    }

    #[test]
    fn r17_settled_gap_scope_and_future_bans() {
        let mut bans = BanSnapshot::default();
        let t = SessionTimeUs;
        let epoch = AdmissionEpoch(1);
        Prohibition::insert(&mut bans.foreground, t(10), Some(t(20)));
        Prohibition::insert(&mut bans.foreground, t(60), None);
        Prohibition::insert(bans.admissions.entry(1).or_default(), t(30), Some(t(40)));
        Prohibition::insert(bans.admissions.entry(2).or_default(), t(45), Some(t(50)));
        assert_eq!(bans.settled_resume(epoch, t(9)), None);
        assert_eq!(bans.settled_resume(epoch, t(20)), Some(t(20)));
        assert_eq!(bans.settled_resume(epoch, t(40)), Some(t(40)));
        assert_eq!(bans.settled_resume(epoch, t(55)), Some(t(40)));
        assert_eq!(bans.settled_resume(AdmissionEpoch(2), t(55)), Some(t(50)));
        assert_eq!(bans.settled_resume(AdmissionEpoch(3), t(55)), Some(t(20)));
    }

    #[test]
    fn r17_settled_gap_minute_policy_retention() {
        let id = MonitorId(9);
        let pipeline = Arc::new(crate::platform::windows::pipeline::Pipeline::new([id].into_iter()));
        let policy = FramePolicy::with_notifications(pipeline.notifier());
        let (_capture, video) = policy.connect_monitor(id).unwrap();
        let mut png = policy.connect_bans(Default::default());
        let _ = policy.publish(Some(window(1, 7)), SessionTimeUs(0), BOUNDARY, false);
        policy.fixture_foreground_change(SessionTimeUs(100));
        let _ = policy.publish(Some(window(1, 7)), SessionTimeUs(101), BOUNDARY, false);
        let point = Bounds { earliest: SessionTimeUs(100), latest: SessionTimeUs(100) };
        for (now, kept) in [(60_000_000, true), (80_500_100, true), (80_500_101, false)] {
            video.media_progress(BOUNDARY.epoch, SessionTimeUs(now), vec![]);
            policy.still_progress(id, BOUNDARY.epoch, SessionTimeUs(now), |_| {});
            assert_eq!(png.latest().prohibited(BOUNDARY.epoch, point), kept);
        }
        assert_eq!(png.latest().settled_trimmed, Some(SessionTimeUs(101)));
    }

    #[test]
    fn progress_is_bound_to_the_selected_monitor_and_lane_before_launch() {
        let pipeline = Arc::new(crate::platform::windows::pipeline::Pipeline::new([MonitorId(9), MonitorId(3)].into_iter()));
        let policy = FramePolicy::with_notifications(pipeline.notifier());
        assert!(policy.connect_monitor(MonitorId(1)).is_none());
        let (_capture, _video9) = policy.connect_monitor(MonitorId(9)).unwrap();
        let (_capture3, video) = policy.connect_monitor(MonitorId(3)).unwrap();
        let epoch = AdmissionEpoch(1);
        video.media_progress(epoch, SessionTimeUs(40), vec![]);
        policy.still_progress(MonitorId(9), epoch, SessionTimeUs(10), |_| {});
        policy.still_progress(MonitorId(9), epoch, SessionTimeUs(10), |_| panic!("unchanged source bounds"));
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
            state.grants = vec![t(5), t(15), t(35), t(55)];
        }
        let point = |at| (epoch, Bounds { earliest: t(at), latest: t(at) });
        policy.fixture_with_write(|| {
            video.media_progress(epoch, t(70), vec![point(32)]);
            video.media_progress(epoch, t(80), vec![point(12)]);
        });
        // Media owners publish asynchronously. Only a subsequent policy write consumes progress.
        drop(policy.write());
        assert_eq!(policy.read().unwrap().unwrap().foreground_bans.len(), 3);
        capture.media_progress(epoch, t(80), vec![point(52)]);
        drop(policy.write());
        {
            let state = policy.read().unwrap().unwrap();
            assert_eq!(state.foreground_bans.iter().map(|ban| ban.start).collect::<Vec<_>>(), [t(10), t(50)]);
            assert_eq!(state.grants, [t(5), t(35), t(55)]);
        }
        video.media_progress(epoch, t(80), vec![]);
        drop(policy.write());
        assert!(!policy.prohibited(epoch, point(12).1));
        assert!(policy.prohibited(epoch, point(52).1));
        capture.media_progress(epoch, t(80), vec![]);
        drop(policy.write());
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
        assert!(png.latest().prohibited(BOUNDARY.epoch, point(19)));
        assert!(!png.latest().prohibited(BOUNDARY.epoch, point(20)));
        let late = policy.connect_bans(Default::default());
        assert!(Arc::ptr_eq(png.snapshot(), late.snapshot()));
        assert!(late.current().prohibited(BOUNDARY.epoch, point(19)));
        drop(late);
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
        assert!(png.latest().prohibited(BOUNDARY.epoch, point(10)));
        assert!(!png.latest().closed_prohibition(BOUNDARY.epoch, point(10)));
        policy.publish(Some(window(1, 7)), SessionTimeUs(20), BOUNDARY, false);
        policy.foreground_unavailable_at(Some(SessionTimeUs(30)));
        policy.publish(Some(window(1, 7)), SessionTimeUs(40), BOUNDARY, false);
        policy.fixture_with_write(|| {
            for (at, expected) in [(9, false), (10, true), (19, true), (20, false),
                (29, false), (30, true), (39, true), (40, false)] {
                assert_eq!(video.latest().bans.prohibited(BOUNDARY.epoch, point(at)), expected);
                assert_eq!(video.latest().bans.closed_prohibition(BOUNDARY.epoch, point(at)), expected);
                for receiver in [&mut png, &mut capture] {
                    assert_eq!(receiver.latest().prohibited(BOUNDARY.epoch, point(at)), expected, "source {at}");
                }
            }
            assert!(png.latest().prohibited(BOUNDARY.epoch, Bounds { earliest: SessionTimeUs(29), latest: SessionTimeUs(30) }));
        });
    }

    // Comparison only. A trusted ordinary pointer down is already admitted by Gate.
    // The test never changes the event time to compute Seen.
    mod preaction_comparison {
        use super::*;
        use crate::platform::windows::{readback, native::{FrameHistory, NativeFrame}, still_time::{self, Adjustment}};
        use crate::protocol::{CaptureEpoch, GeometryEpoch, UncertaintyUs};

        fn frame(t: i64) -> FrameMetadata {
            let mut f = readback::fixture_pixels(t as u64).metadata;
            f.source_t_us = SessionTimeUs(t);
            f.recv_t_us = SessionTimeUs(t + 1);
            f
        }

        fn compare(policy: &FramePolicy, frames: &[FrameMetadata], at: i64, adjustment: Adjustment,
            refresh: (u32, u32), fallback: bool, trusted: bool, elevated: bool,
        ) -> (Option<i64>, Option<i64>) {
            let snapshot = policy.still_snapshot();
            let source = window(1, 7);
            let proof = ForegroundAtReceipt { window: source.window, process: source.process, focus: None };
            let at = SessionTimeUs(at);
            let target = frame(1);
            let epoch = target.admission;
            let Some((interval, window)) = snapshot.action_selection(target.geometry.id, target.id.epoch,
                epoch, at, trusted.then_some(proof), elevated.then(|| visit(source)), fallback) else { return (None, None) };
            let mut history = FrameHistory::default();
            history.records.extend(frames.iter().cloned().map(|m| NativeFrame::record(m.into())));
            let pair = still_time::preceding_in_window(&history, interval, adjustment, refresh, window);
            let time = |f: &NativeFrame| f.metadata.source_t_us.0;
            (pair.before.ok().map(time), pair.seen.ok().map(time))
        }

        #[test]
        fn r17_preaction_compare_attempt9() {
            // Actual receipt and video source times, synthetic foreground limits.
            // No claim that these video frames still had resident PNG pixels.
            for (seq, at, source, delta) in [(69, 1_899_964, 1_898_291, 1_658),
                (390, 23_316_006, 23_264_829, -16_000), (446, 27_277_006, 27_214_812, -16_000),
                (574, 34_740_021, 34_698_099, -16_000)] {
                let policy = FramePolicy::default();
                policy.fixture_foreground_change(SessionTimeUs(at + delta));
                let mut frames = vec![frame(source)];
                if delta < 0 { frames.push(frame(at - 1)); }
                let select = |fallback| compare(&policy, &frames, at,
                    Adjustment::from_receipt(SessionTimeUs(at), None).unwrap(), (60, 1), fallback, true, false);
                let old = select(false);
                let candidate = select(true);
                eprintln!("PERF_LAST phase=preaction_compare seq={seq} synthetic_delta_us={delta} old={old:?} candidate={candidate:?}");
                assert_eq!(candidate, (Some(source), (seq != 69).then_some(source)));
                assert_eq!(old, if seq == 69 { candidate } else { (None, None) });
            }
        }

        #[test]
        fn r17_preaction_compare_limits_and_scope() {
            let policy = FramePolicy::default();
            let at = SessionTimeUs(100_000);
            policy.fixture_foreground_change(SessionTimeUs(95_000));
            let frames = [90_000, 90_001, 94_999, 95_000, 99_999].map(frame);
            let select = |frames: &[FrameMetadata], boundary, refresh| compare(&policy, frames, at.0,
                Adjustment::provider(SessionTimeUs(boundary)), refresh, true, true, false);
            let hz = (100, 1);
            assert_eq!(select(&frames, at.0, hz), (Some(94_999), Some(90_000)));
            assert_eq!(select(&frames, 90_001, hz), (Some(90_000), None));
            assert_eq!(select(&frames, at.0, (0, 0)), (Some(94_999), None));
            assert_eq!(select(&[], at.0, hz), (None, None));
            for (trusted, elevated) in [(false, false), (true, true)] {
                assert_eq!(compare(&policy, &frames, at.0, Adjustment::provider(at), hz, true, trusted, elevated),
                    (None, None));
            }
            let mut invalid = [94_991, 94_992, 94_993, 94_994, 94_999].map(frame);
            invalid[0].geometry.id.epoch = GeometryEpoch(2);
            invalid[1].id.epoch = CaptureEpoch(2);
            invalid[2].admission = AdmissionEpoch(2);
            invalid[3].capture_source = crate::package::metadata::SelectedSourceKind::Elevated;
            invalid[4].source_uncertainty_us = Some(UncertaintyUs(1));
            assert_eq!(select(&invalid, at.0, hz), (None, None));
            // An earlier exclusion must not be crossed, even by Seen.
            policy.publish(Some(window(1, 7)), SessionTimeUs(110_000), BOUNDARY, false);
            policy.fixture_foreground_change(SessionTimeUs(115_000));
            let gap = [94_999, 109_999, 110_000, 115_000].map(frame);
            assert_eq!(compare(&policy, &gap[..2], 120_000, Adjustment::provider(SessionTimeUs(120_000)),
                hz, true, true, false), (None, None));
            let after = |t| compare(&policy, &gap, t, Adjustment::provider(SessionTimeUs(t)), hz, true, true, false);
            assert_eq!(after(115_000), (Some(110_000), None));
            assert_eq!(after(120_000), (Some(110_000), Some(110_000)));
            policy.publish(None, SessionTimeUs(116_000), BOUNDARY, false);
            assert_eq!(after(120_000), (None, None));
            let closed = FramePolicy::default();
            closed.fixture_foreground_change(SessionTimeUs(95_000));
            closed.publish(Some(window(1, 7)), at, BOUNDARY, false);
            let bans = closed.still_snapshot().bans;
            assert_eq!(bans.preaction_window(BOUNDARY.epoch, SessionTimeUs(99_999)).unwrap().latest.0, 94_999);
            assert!(bans.preaction_window(BOUNDARY.epoch, at).is_none());
            let lost = FramePolicy::default();
            lost.foreground_unavailable_at(Some(SessionTimeUs(95_000)));
            assert_eq!(compare(&lost, &frames, at.0, Adjustment::provider(at), hz, true, true, false), (None, None));
            let mixed = FramePolicy::default();
            mixed.fixture_foreground_change(SessionTimeUs(95_000));
            mixed.foreground_unavailable_at(Some(SessionTimeUs(96_000)));
            assert_eq!(compare(&mixed, &frames, at.0, Adjustment::provider(at), hz, true, true, false), (None, None));
            let admission = FramePolicy::default();
            admission.publish(None, at, BOUNDARY, false);
            assert_eq!(compare(&admission, &frames, at.0, Adjustment::provider(at), hz, true, true, false),
                (None, None));
        }
    }

    #[test]
    fn r17_preaction_switch_after_occurrence_preserves_before_and_seen() {
        use crate::platform::windows::{readback, still_time::{Adjustment, preceding_records}};
        let at = SessionTimeUs(100_000);
        let frames = [90_000, 99_999, 100_000, 101_000].map(|time| {
            let mut frame = readback::fixture_pixels(time as u64).metadata;
            frame.source_t_us = SessionTimeUs(time);
            frame.recv_t_us = SessionTimeUs(time + 1);
            frame
        });
        for delay in [1_000, 5_000, 20_000, 50_000] {
            let policy = FramePolicy::default();
            let mut input = policy.connect_media(Default::default());
            let first = window(1, 7);
            let proof = ForegroundAtReceipt { window: first.window, process: first.process, focus: None };
            let select = |snapshot: &MediaSnapshot| {
                let interval = snapshot.action_interval(frames[0].geometry.id, frames[0].id.epoch,
                    BOUNDARY.epoch, at, proof, None)?;
                let pair = preceding_records(frames.iter().rev().map(|m| (m.source_t_us, m)),
                    false, interval, Adjustment::provider(at), (100, 1));
                Some((pair.before.unwrap(), pair.seen.unwrap()))
            };
            policy.publish(Some(first), SessionTimeUs(20), BOUNDARY, false);
            let original = select(input.latest());
            assert_eq!(original, Some((SessionTimeUs(99_999), SessionTimeUs(90_000))));
            policy.publish(Some(window(2, 8)), SessionTimeUs(at.0 + delay), BOUNDARY, false);
            assert_eq!(select(input.latest()), original, "switch +{delay} us");
            policy.foreground_unavailable_at(Some(SessionTimeUs(at.0 + delay)));
            assert_eq!(select(input.latest()), original, "later ban +{delay} us");
            policy.foreground_unavailable_at(Some(at));
            assert_eq!(select(input.latest()), None, "late ban at occurrence");
        }
    }

    #[test]
    fn recognized_action_uses_its_receipt_across_an_ordinary_switch() {
        let policy = FramePolicy::default();
        let mut input = policy.connect_media(Default::default());
        let geometry = crate::protocol::GeometryId { monitor: MonitorId(1), epoch: crate::protocol::GeometryEpoch(1) };
        let first = window(1, 7);
        let proof = ForegroundAtReceipt { window: first.window, process: first.process, focus: None };
        policy.publish(Some(first), SessionTimeUs(20), BOUNDARY, false);
        policy.publish(Some(window(2, 8)), SessionTimeUs(50), BOUNDARY, false);
        let action = |snapshot: &MediaSnapshot| snapshot.action_interval(geometry, crate::protocol::CaptureEpoch(1),
            BOUNDARY.epoch, SessionTimeUs(40), proof, None);
        assert!(action(input.latest()).is_some());
        policy.foreground_unavailable_at(Some(SessionTimeUs(35)));
        assert!(action(input.latest()).is_none());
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

    // Two policy reads as in monitor intake. No native GPU copy is needed.
    #[test]
    fn r17_diag_wgc_policy_between_copy_checks() {
        for (foreground, admission) in [(true, true), (false, true), (true, false)] {
            for (end_delta, uncertainty, rejected) in [
                (None, 0, true), (Some(-1), 0, false), (Some(0), 0, false),
                (Some(1), 0, true), (Some(0), 1, true), (Some(-1), 1, false),
            ] {
                let owner = FramePolicy::default();
                let mut media = owner.connect_media(Default::default());
                let mut meta = super::super::super::readback::fixture_pixels(1).metadata;
                meta.source_uncertainty_us = Some(crate::protocol::UncertaintyUs(uncertainty));
                let (epoch, bounds) = meta.retained_source();
                let t = meta.source_t_us.0;
                let start = SessionTimeUs(t - 10);
                if foreground { owner.foreground_unavailable_at(Some(start)); }
                if admission { owner.publish(None, start, BOUNDARY, false); }
                let before = &media.latest().bans;
                #[cfg(feature = "dev-log")]
                assert_eq!(before.open_sources(epoch, bounds), (foreground, admission));
                assert!(before.rejects(&meta));
                assert!(!before.closed_prohibition(epoch, bounds));
                if let Some(delta) = end_delta {
                    owner.publish(Some(window(1, 7)), SessionTimeUs(t + delta), BOUNDARY, false);
                }
                let after = &media.latest().bans;
                assert_eq!(after.rejects(&meta), rejected, "delta={end_delta:?} uncertainty={uncertainty}");
                assert_eq!(after.closed_prohibition(epoch, bounds), rejected && end_delta.is_some());
                eprintln!("PERF_LAST phase=wgc_policy foreground={foreground} admission={admission} end_delta={end_delta:?} uncertainty={uncertainty} rejected={rejected}");
            }
        }
    }

    #[test]
    fn open_ban_can_end_before_a_queued_wgc_source() {
        let epoch = BOUNDARY.epoch;
        let point = |t| Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) };
        let mut bans = BanSnapshot::default();
        Prohibition::insert(&mut bans.foreground, SessionTimeUs(10), Some(SessionTimeUs(20)));
        Prohibition::insert(&mut bans.foreground, SessionTimeUs(30), None);
        assert!(bans.closed_prohibition(epoch, point(19)));
        assert!(!bans.closed_prohibition(epoch, point(20)));
        assert!(!bans.closed_prohibition(epoch, point(40)));
        assert!(bans.prohibited(epoch, point(40)));
        #[cfg(feature = "dev-log")]
        assert_eq!(bans.open_sources(epoch, point(40)), (true, false));
        assert!(Prohibition::release(&mut bans.foreground, SessionTimeUs(40)));
        assert!(bans.closed_prohibition(epoch, point(39)));
        assert!(!bans.prohibited(epoch, point(40)));
        // A separate restriction received during the copy applies only to its epoch.
        Prohibition::insert(bans.admissions.entry(epoch.0).or_default(), SessionTimeUs(40), None);
        assert!(bans.prohibited(epoch, point(40)));
        assert!(!bans.closed_prohibition(epoch, point(40)));
        assert!(!bans.prohibited(AdmissionEpoch(2), point(40)));
        #[cfg(feature = "dev-log")]
        {
            assert_eq!(bans.open_sources(epoch, point(40)), (false, true));
            assert_eq!(bans.open_sources(AdmissionEpoch(2), point(40)), (false, false));
            Prohibition::insert(&mut bans.foreground, SessionTimeUs(40), None);
            assert_eq!(bans.open_sources(epoch, point(40)), (true, true));
        }
    }

    #[test]
    fn delayed_foreground_loss_precedes_the_next_admission_grant() {
        let policy = FramePolicy::default();
        let second = AdmissionBoundary { epoch: AdmissionEpoch(2), time: SessionTimeUs(100), qpc: QpcTick(100) };
        policy.publish(Some(window(1, 7)), SessionTimeUs(10), BOUNDARY, false);
        policy.publish(Some(window(2, 8)), SessionTimeUs(110), second, false);
        policy.foreground_unavailable_at(Some(SessionTimeUs(90)));
        let point = |t| Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) };
        assert!(!policy.prohibited(BOUNDARY.epoch, point(89)));
        assert!(policy.prohibited(BOUNDARY.epoch, point(90)));
        assert!(policy.prohibited(second.epoch, point(109)));
        assert!(!policy.prohibited(second.epoch, point(110)));
        assert!(policy.try_current(second.epoch, SessionTimeUs(110)).unwrap().is_some());
    }

    #[test]
    fn late_loss_stops_at_first_subsequent_grant() {
        let policy = FramePolicy::default();
        for (start, pid) in [(10, 7), (40, 8), (70, 9)] {
            policy.publish(Some(window(1, pid)), SessionTimeUs(start), BOUNDARY, false);
        }
        policy.foreground_unavailable_at(Some(SessionTimeUs(25)));
        let prohibited = |t| policy.prohibited(BOUNDARY.epoch,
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
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        policy.publish_elevated(visit, QpcTick(100), QpcTick(200), SessionTimeUs(200), BOUNDARY, clock);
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
    fn same_visit_renewal_refreshes_capture_without_rotating_generation() {
        let policy = FramePolicy::default();
        let wake = std::sync::Arc::new(channel::Wake::default());
        let mut capture = policy.connect_media(wake.clone());
        let binding = visit(window(10, 7));
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        let renew = |at| policy.publish_elevated(binding, QpcTick(0), QpcTick(at), SessionTimeUs(at), BOUNDARY, clock);
        renew(0);
        assert!(wake.take());
        drop(policy.write());
        assert!(!wake.take());
        let first = capture.latest().elevated().unwrap().clone();
        assert!(first.fresh(SessionTimeUs(50_000)));
        assert!(!first.fresh(SessionTimeUs(50_001)));
        let ban_wake = std::sync::Arc::new(channel::Wake::default());
        let mut bans = policy.connect_bans(ban_wake.clone());
        let _ = ban_wake.take();
        renew(30_000);
        renew(60_000);
        assert!(wake.take());
        assert!(!ban_wake.take());
        let renewed = capture.latest().elevated().unwrap();
        assert_eq!(renewed.generation, first.generation);
        assert_eq!(renewed.observed, SessionTimeUs(60_000));
        assert!(renewed.capture_visit_at(BOUNDARY.epoch, SessionTimeUs(60_000), SessionTimeUs(61_000)));
        policy.restrict_elevated(binding, QpcTick(62_000));
        assert!(capture.latest().elevated().is_none());
        assert!(ban_wake.take());
        let at = SessionTimeUs(62_000);
        assert!(bans.latest().prohibited(BOUNDARY.epoch, Bounds { earliest: at, latest: at }));
    }

    #[test]
    fn retired_visit_cannot_reopen_an_old_capture() {
        let policy = FramePolicy::default();
        let mut input = policy.connect_media(Default::default());
        let first = visit(window(10, 7));
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        let open = |binding| policy.publish_elevated(binding, QpcTick(100), QpcTick(200),
            SessionTimeUs(200), BOUNDARY, clock);
        open(first);
        let held = input.latest().elevated().unwrap().clone();
        assert!(held.capture_visit_at(BOUNDARY.epoch, SessionTimeUs(150), SessionTimeUs(200)));
        policy.restrict_elevated(first, QpcTick(150));
        policy.restrict_elevated(first, QpcTick(180));
        open(first);
        assert!(input.latest().elevated().is_none());
        let next = visit(window(11, 7));
        policy.publish_elevated(next, QpcTick(190), QpcTick(200), SessionTimeUs(200), BOUNDARY, clock);
        open(first); // Late reply for the previous window.
        assert_eq!(input.latest().elevated().unwrap().elevated_visit(), Some(next));
        policy.restrict_elevated(first, QpcTick(145));
        let current = input.latest();
        assert_eq!(current.elevated().unwrap().elevated_visit(), Some(next));
        let allowed = |t| !current.bans.prohibited(BOUNDARY.epoch, Bounds { earliest: SessionTimeUs(t), latest: SessionTimeUs(t) });
        assert!(allowed(144) && !allowed(145) && !allowed(189) && allowed(190));
        println!("PERF_PAUSE visit before={} at={} later={}", allowed(144), allowed(150), allowed(179));
        assert!(allowed(144) && !allowed(150) && !allowed(179));
    }

    #[test]
    fn late_action_cannot_borrow_a_new_elevated_visit_at_the_same_hwnd() {
        let policy = FramePolicy::default();
        let mut input = policy.connect_media(Default::default());
        let target = window(10, 7);
        let first = visit(target);
        let next = VisitBinding { focus_generation: FocusGeneration(2), ..first };
        let proof = ForegroundAtReceipt { window: target.window, process: target.process, focus: None };
        let geometry = crate::protocol::GeometryId { monitor: MonitorId(1), epoch: crate::protocol::GeometryEpoch(1) };
        let action = |snapshot: &MediaSnapshot, binding, time| snapshot.action_interval(
            geometry, crate::protocol::CaptureEpoch(1), BOUNDARY.epoch, SessionTimeUs(time), proof, Some(binding),
        ).is_some();
        publish_elevated(&policy, first);
        assert!(action(input.latest(), first, 140));
        policy.restrict_elevated(first, QpcTick(150));
        let clock = ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) };
        policy.publish_elevated(next, QpcTick(190), QpcTick(210), SessionTimeUs(210), BOUNDARY, clock);
        let current = input.latest();
        assert!(!action(current, first, 140));
        assert!(!action(current, first, 190));
        assert!(!action(current, next, 189));
        assert!(action(current, next, 190));
    }

    #[test]
    fn closing_media_does_not_create_or_renew_a_binding_and_keeps_delivered_bans() {
        let policy = FramePolicy::default();
        let mut input = policy.connect_media(Default::default());
        let mut bans = policy.connect_bans(Default::default());
        let point = Bounds { earliest: SessionTimeUs(150), latest: SessionTimeUs(150) };
        assert!(input.latest().elevated().is_none());
        let visit = visit(window(10, 7));
        publish_elevated(&policy, visit);
        assert!(input.latest().elevated().is_some());
        policy.restrict_elevated(visit, QpcTick(150));
        drop(policy);
        assert!(input.latest().bans.prohibited(BOUNDARY.epoch, point));
        assert!(input.latest().elevated().is_none());
        assert!(bans.latest().prohibited(BOUNDARY.epoch, point));
        assert!(bans.latest().prohibited(BOUNDARY.epoch, point));
        let policy = FramePolicy::default();
        let mut pending = policy.connect_media(Default::default());
        publish_elevated(&policy, visit);
        drop(policy);
        assert!(pending.latest().elevated().is_none());

        let mut empty = FramePolicy::default().connect_media(Default::default());
        assert!(empty.latest().elevated().is_none());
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
