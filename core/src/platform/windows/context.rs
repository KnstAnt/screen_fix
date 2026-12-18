mod busy;
#[cfg(feature = "dev-log")]
mod refresh_diagnostics;
mod clipboard_staging;
pub(super) mod cursor;
mod events;
pub(super) use events::{Foreground, ForegroundInbox};
mod elevated;
mod frame_policy;
pub(super) use frame_policy::{ELEVATED_FRAME_WAIT_US, FrameApproval, FramePolicy, BanSnapshot, MediaBans, MediaPolicy, MediaProgress, MediaSnapshot, Transition};
mod hung;
mod ime;
pub(super) use ime::State as ImeState;
pub(super) mod identity;
mod location;
mod queries;
pub(super) use queries::PointerLink;
mod routes;
mod timeline;
mod uia;
pub(super) use uia::FocusGuard;
mod uia_commits;
mod settings;
mod version;
mod windows;

use std::{collections::VecDeque, time::{Duration, Instant}};

use serde_json::{Value, json};
use screen_fix_native_observation::LossSpan;
use screen_fix_protocol::ipc::{FocusAtReceipt, elevated::{ReadBinding, VisitBinding}};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_FOCUS, EVENT_OBJECT_HIDE, EVENT_OBJECT_IME_CHANGE,
    EVENT_OBJECT_IME_HIDE, EVENT_OBJECT_IME_SHOW, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE,
    EVENT_OBJECT_SHOW, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_SWITCHEND, EVENT_SYSTEM_SWITCHSTART, GetClassNameW, GetForegroundWindow, OBJID_CARET, OBJID_CURSOR, OBJID_WINDOW,
};

use crate::{
    devlog::devlog,
    capture::{context::{BusyLevel, InputSettings, TextTarget}, save::SaveWindowContext},
    config::ResolvedCaptureConfig,
    package::outcome::{LossEvidence, LossProducer, LossReason},
    package::row::MessageTick,
    protocol::{BoundedList, ClockOrigin, CoarseTime, Evidence, FocusGeneration, GeometryId, MonitorId, PhysicalPoint, QpcTick, RequestId, SessionTimeUs, WindowId, ipc::{ForegroundAtReceipt, ProcessInstance}},
};

use self::{
    clipboard_staging::ClipboardStaging,
    events::{DISPLAY_CHANGE, Notice, Notifications, SETTINGS_CHANGE},
    identity::{ApprovedProcesses, MetadataScrubber, ProcessHandle, WindowProcess},
    location::LocationLimiter,
    queries::{Classification, PointerBackend, Queries},
    routes::DisplayRoutes,
    timeline::VisitTimeline,
    windows::{FocusSnapshot, WindowMetadata},
};
use crate::platform::windows::controller::Receipt;

use super::{ProbeError, clock, display, unavailable};

const WINDOW_REFRESH: Duration = Duration::from_millis(100);
const FUTURE_NOTICE_LIMIT: usize = 1024;
/// How long a classified foreground access stays cached. The selector
/// re-classifies the foreground at the same period.
pub(super) const ACCESS_RECHECK: Duration = Duration::from_millis(250);
const ACCESS_CACHE_LIMIT: usize = 64;
const CURSOR_STAGING_LIMIT: usize = 16;
const FUTURE_COMMIT_LIMIT: usize = 4;

/// File metadata is sampled by the startup coordinator before input capture.
/// This describes the approved file at startup, not a loaded process image.
pub(super) struct ExecutableVersions(Vec<(crate::config::ExecutableIdentity, Option<version::ExecutableVersion>)>);

impl ExecutableVersions {
    pub fn read(config: &ResolvedCaptureConfig) -> Self {
        let scrubber = MetadataScrubber::new();
        Self(config.profile().approved_identities().iter().map(|identity| {
            (identity.clone(), version::ExecutableVersion::read(identity.executable(), &scrubber))
        }).collect())
    }
}

pub(super) fn same_pointer_visit(a: VisitBinding, b: VisitBinding) -> bool {
    VisitBinding { focus_generation: b.focus_generation, focus_revision: b.focus_revision, ..a } == b
}

#[derive(Clone, Copy)]
pub(super) struct Visit {
    pub generation: FocusGeneration,
    pub started_at: QpcTick,
    pub foreground: WindowProcess,
    pub native: Option<FocusSnapshot>,
    uia_blocked: Option<uia::ReadUnavailable>,
    elevated: Option<(VisitBinding, FocusAtReceipt)>,
}

impl Visit {
    /// Pointer dispatch and reuse share the same foreground and grant scope.
    pub fn same_pointer_target(previous: Option<Self>, current: Option<Self>) -> bool {
        previous.zip(current).is_some_and(|(a, b)| {
            a.foreground == b.foreground && match (a.elevated, b.elevated) {
                (None, None) => true,
                (Some((a, _)), Some((b, _))) => same_pointer_visit(a, b),
                _ => false,
            }
        })
    }

    pub fn is_elevated(self) -> bool { self.elevated.is_some() }

    pub fn elevated_binding(self) -> Option<VisitBinding> { self.elevated.map(|(binding, _)| binding) }

    pub fn receipt_proof(self) -> ForegroundAtReceipt {
        ForegroundAtReceipt {
            window: self.foreground.window,
            process: self.foreground.process,
            focus: self.elevated.map(|(_, focus)| focus).or_else(|| self.native.map(|native| native.focus)),
        }
    }

    pub fn clipboard_focus_is_current(self) -> bool {
        self.elevated.is_none() && self.uia_blocked.is_none() && WindowProcess::foreground() == Some(self.foreground)
            && FocusSnapshot::read(self.foreground).is_some_and(|native| native.focus.password_style != Some(true)
                && !native.hung && !native.active_fallback && self.native.is_some_and(|expected| native.focus == expected.focus))
    }

    pub fn elevated_clipboard_focus_is_current(self) -> bool {
        let Some((binding, focus)) = self.elevated else { return false; };
        focus.password_style == Some(false)
            && screen_fix_elevated::normal_capture_desktop(binding.foreground.thread)
            && WindowProcess::foreground() == Some(self.foreground)
            && FocusSnapshot::read(self.foreground).is_some_and(|native| native.matches_identity(focus)
                && native.focus.password_style != Some(true) && !native.hung && !native.active_fallback)
    }

}

#[derive(Clone, Copy)]
pub(super) enum ReceiptFocus {
    Pending(Visit),
    Classified(Visit, TextTarget, Option<QpcTick>),
    Historical(Visit),
    Unknown,
}

impl ReceiptFocus {
    pub fn target(self, origin: ClockOrigin, deadline: SessionTimeUs) -> TextTarget {
        match self {
            Self::Classified(_, TextTarget::Password, _) => TextTarget::Password,
            Self::Classified(_, target, Some(at)) if origin.time(at).is_ok_and(|at| at <= deadline) => target,
            _ => TextTarget::PossiblySensitive,
        }
    }

    pub fn generation(self) -> Option<FocusGeneration> {
        self.visit().map(|visit| visit.generation)
    }

    pub fn visit(self) -> Option<Visit> {
        match self {
            Self::Pending(visit) | Self::Classified(visit, _, _) | Self::Historical(visit) => Some(visit),
            Self::Unknown => None,
        }
    }
}

/// The visit timeline's attribution of a hook-only receipt (remediation §6.4).
#[derive(Clone, Copy)]
pub(super) enum HookReceipt {
    /// One visit was verified throughout the receipt's uncertainty interval.
    Covered(Visit),
    /// The focus changed inside the interval while the foreground stayed in
    /// the same approved process instance, with no other foreground between
    /// the two visits; `before` is the focus generation that ended.
    FocusUncertain { before: FocusGeneration, after: Visit },
    /// No sweep has verified the timeline through the receipt yet.
    Pending,
    /// The foreground at the receipt is unknown or was not approved.
    Unknown,
}

/// What ended an open elevated visit, from its earliest possible stamp.
#[derive(Clone, Copy)]
pub(super) enum Invalidation {
    /// The foreground, the desktop or the displays may have changed, or a
    /// notice loss may have hidden such a change: the visit closes.
    Foreground(QpcTick),
    /// Only the focus changed: the visit's input is suspended.
    Focus(QpcTick),
}

impl Invalidation {
    fn new(before: QpcTick, foreground: bool) -> Self {
        if foreground { Self::Foreground(before) } else { Self::Focus(before) }
    }

    fn before(self) -> QpcTick {
        match self {
            Self::Foreground(before) | Self::Focus(before) => before,
        }
    }

    /// The earlier stamp of both; a foreground change outweighs a focus change.
    fn merge(self, other: Self) -> Self {
        let foreground = matches!(self, Self::Foreground(_)) || matches!(other, Self::Foreground(_));
        Self::new(self.before().min(other.before()), foreground)
    }
}

pub(super) struct ConfirmedText {
    pub visit: Visit,
    pub revision: u64,
    pub source_read: Option<ReadBinding>,
    pub callback_at: QpcTick,
    pub observed_at: QpcTick,
    pub text: String,
    /// False for invalid UTF-16, written with U+FFFD as `status:"invalid"` (I7).
    pub valid: bool,
}

/// A context health condition for the context stream. An activity loss is
/// also an L-auxiliary fault report (§6.2 rows 14–15).
pub(super) struct ContextHealth {
    pub kind: crate::package::outcome::HealthKind,
    pub failure: crate::package::diagnostics::Failure,
    pub at: QpcTick,
    pub count: Option<u64>,
    pub activity_lost: bool,
}

/// An interval with an unapproved or unknown foreground (C5, D-3 A). Its input
/// is suppressed and counted; no identity is recorded.
pub(super) struct Suppression {
    pub start: SessionTimeUs,
    pub end: Option<SessionTimeUs>,
    pub reason: SuppressionReason,
    pub input: u64,
}

/// Why the input of a suppression interval was not recorded (C5).
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SuppressionReason {
    /// An approved foreground whose token the source cannot support (D-8 A).
    IneligibleToken,
    /// An approved elevated foreground without a collector (E4).
    ElevatedSourceUnavailable,
    NonApprovedApp,
    UnknownForeground,
}

/// Why the Recorder's access to a foreground process is not known.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessUnknown {
    /// The token rules out every source for this release: another user,
    /// session or logon, a protected or SYSTEM process, an unsupported
    /// integrity or split-token pair (D-8 A).
    Ineligible,
    /// The process cannot be classified: it exited, or its image or token
    /// could not be read.
    Unclassified,
}

/// Open and unwritten suppression intervals; a further one extends the last.
const SUPPRESSION_LIMIT: usize = 32;

/// Retain the newest arrivals in FIFO order.
pub(super) fn stage_latest<T>(queue: &mut VecDeque<T>, limit: usize, item: T) {
    if queue.len() == limit { queue.pop_front(); }
    queue.push_back(item);
}

/// Context losses waiting for the context journal, at most one per reason (C3).
#[derive(Default)]
struct Losses(Vec<(LossReason, LossSpan)>);

impl Losses {
    fn begin_countdown_drain(&mut self, observed_at: QpcTick) {
        self.0.retain(|(_, span)| span.last >= observed_at);
    }

    fn close_pending(&mut self, pending: [Option<LossSpan>; 2], cutoff: QpcTick) {
        // Filter sources before merging. A later source cannot enlarge an earlier gap.
        self.0.retain(|(_, span)| span.first <= cutoff);
        for span in pending.into_iter().flatten().filter(|span| span.first <= cutoff) {
            self.note(LossReason::NotificationOverflow, span);
        }
    }

    fn clipboard_before_resume(&mut self, end: QpcTick) -> Option<LossSpan> {
        self.0.iter().position(|(reason, span)| *reason == LossReason::ClipboardQueue && span.first < end)
            .map(|index| self.0.remove(index).1)
    }

    fn take_notification_overflow(&mut self) -> Option<LossSpan> {
        let index = self.0.iter().position(|(reason, _)| *reason == LossReason::NotificationOverflow)?;
        Some(self.0.remove(index).1)
    }

    fn note(&mut self, reason: LossReason, span: LossSpan) {
        if span.count == 0 { return; }
        match self.0.iter_mut().find(|(noted, _)| *noted == reason) {
            Some((_, noted)) => noted.merge(span),
            None => self.0.push((reason, span)),
        }
    }
}

/// The foreground read at the start of a context poll.
struct ForegroundRead {
    window: WindowId,
    /// The foreground window's identity, when it matches `window`.
    observed: Option<WindowProcess>,
    /// The hung window a verified Ghost replaced (IMG-8).
    replaced: Option<WindowProcess>,
    /// The approved, ordinary foreground, if any.
    approved: Option<WindowProcess>,
    /// The condition that refused approval, for the development log.
    refusal: Option<&'static str>,
}

/// What one context poll found before its window sweep.
struct PollFacts {
    foreground: ForegroundRead,
    invalidated: bool,
    foreground_changed: bool,
    display_changed: bool,
}

/// What the new notices of a context poll require.
#[derive(Default)]
struct NoticeScan {
    sweep: bool,
    invalidated: bool,
    foreground: bool,
    display: bool,
}

pub(super) struct Context<'a> {
    notifications: Notifications,
    // Already counted in the ledger. The first ordinary snapshot must
    // not borrow a WinEvent tick from a sequence with missing notices.
    opening_loss: Option<LossSpan>,
    losses: Losses,
    /// Elevated TextEdit losses waiting to become typed input losses (I7).
    text_losses: Losses,
    health: Vec<ContextHealth>,
    uia_lost: bool,
    suppressions: Vec<Suppression>,
    location: LocationLimiter,
    queries: Queries,
    elevated: elevated::Observations,
    ime: ime::Reader,
    last_ime_focus: Option<(FocusGeneration, ImeState)>,
    future_text: VecDeque<uia_commits::Commit>,
    clipboard: ClipboardStaging,
    cursor: cursor::Tracker,
    busy: busy::Busy,
    executable_versions: ExecutableVersions,
    cursor_completions: VecDeque<cursor::Completion>,
    routes: DisplayRoutes<'a>,
    future_notices: VecDeque<Notice>,
    approvals: ApprovedProcesses<'a>,
    /// Foreground access per process, until its expiry.
    ordinary_access: VecDeque<(ProcessInstance, Instant, Result<screen_fix_elevated::ForegroundAccess, AccessUnknown>)>,
    scrubber: MetadataScrubber,
    timeline: VisitTimeline,
    pub(super) input_cuts: Vec<crate::package::journal::InputRange>,
    hung: hung::Hung,
    observed_foreground_window: WindowId,
    observed_foreground: Option<WindowProcess>,
    next_sweep: Instant,
    #[cfg(feature = "dev-log")]
    refresh_diagnostics: refresh_diagnostics::History,
    started: bool,
}

impl<'a> Context<'a> {
    pub fn start(cursor_port: cursor::Port, config: &'a ResolvedCaptureConfig, topology: &'a display::topology::BufferTopology,
        executable_versions: ExecutableVersions, foreground: ForegroundInbox) -> Result<Self, ProbeError> {
        let now = Instant::now();
        let scrubber = MetadataScrubber::new();
        let queries = Queries::start(scrubber.clone())?;
        let clipboard = ClipboardStaging::start(config)?;
        Ok(Self {
            notifications: Notifications::start(foreground)?, opening_loss: None, losses: Losses::default(), text_losses: Losses::default(),
            health: Vec::new(), uia_lost: false,
            suppressions: Vec::new(), location: LocationLimiter::new(), queries, elevated: elevated::Observations::default(), ime: ime::Reader::spawn()?, last_ime_focus: None,
            future_text: VecDeque::with_capacity(FUTURE_COMMIT_LIMIT),
            clipboard, cursor: cursor::Tracker::start(cursor_port), busy: busy::Busy::default(),
            executable_versions,
            cursor_completions: VecDeque::with_capacity(CURSOR_STAGING_LIMIT),
            routes: DisplayRoutes::new(config, topology, now),
            future_notices: VecDeque::with_capacity(FUTURE_NOTICE_LIMIT),
            approvals: ApprovedProcesses::new(config.profile()), ordinary_access: VecDeque::with_capacity(ACCESS_CACHE_LIMIT), scrubber,
            timeline: VisitTimeline::new(), input_cuts: Vec::new(),
            hung: hung::Hung::new(now), observed_foreground_window: WindowId(0),
            observed_foreground: None, next_sweep: now,
            #[cfg(feature = "dev-log")] refresh_diagnostics: Default::default(),
            started: false,
        })
    }

    // Process the last ordinary notices before Pause resets the visit or Stop seals Input.
    pub fn close_input_visit(&mut self, receipt: Receipt, end: QpcTick) -> Result<(), ProbeError> {
        let Some(old) = self.timeline.current().filter(|v| !v.is_elevated()) else { return Ok(()) };
        let (notices, lost) = self.take_notices(receipt, end);
        let scan = self.scan_notices(&notices);
        if (scan.invalidated || lost != 0 || self.queries.changed())
            && let Some(cut) = ordinary_input_cut(receipt, old, self.timeline.swept(), end,
                &notices, !scan.foreground && lost == 0)?
        {
            self.input_cuts.push(cut);
        }
        Ok(())
    }

    pub fn pause(&mut self, at: QpcTick) -> Result<u64, ProbeError> {
        self.reset_visit(at, false)
    }

    pub(super) fn reset_visit(&mut self, at: QpcTick, focus_suspended: bool) -> Result<u64, ProbeError> {
        self.discard_elevated_clipboard(None);
        let generation = self.timeline.reset(at)?;
        // The final drain before the pause wrote every interval up to the cutoff.
        self.suppressions.clear();
        self.location.reset();
        self.ordinary_access.clear();
        self.queries.set_focus(generation, None, Instant::now(), focus_suspended)?;
        self.elevated = elevated::Observations::default();
        self.ime.focus_changed(None);
        self.last_ime_focus = None;
        self.future_text.clear();
        self.opening_loss = None;
        self.clipboard.pause(at);
        let staged = self.cursor_completions.len();
        self.cursor_completions.retain(|change| change.received() < at);
        let discarded = (staged - self.cursor_completions.len()) as u64;
        self.cursor.reset_observation(at);
        self.routes.reset();
        self.observed_foreground_window = WindowId(0);
        self.observed_foreground = None;
        self.busy = busy::Busy::default();
        self.started = false;
        Ok(discarded)
    }

    pub fn stop_enrichment(&mut self) {
        self.notifications.enrichment.request_stop();
    }

    pub fn enrichment_running(&self) -> bool {
        self.notifications.enrichment.running()
    }

    pub fn close_hung_observation(&mut self) -> Vec<Value> {
        self.queries.stop_reads();
        self.hung.close()
    }

    pub fn discard_countdown_notifications(&mut self, observed_at: QpcTick) {
        // This sample precedes the Starting admission read. Start may have
        // opened since then, so keep equal and later receipts for normal intake.
        // Staging can evict a retained receipt and merge it with an older
        // loss of the same kind. Retire countdown losses before that merge.
        self.losses.begin_countdown_drain(observed_at);
        self.discard_paused_notifications(observed_at, observed_at);
        std::mem::swap(&mut self.notifications.resumed, &mut self.future_notices);
        for span in self.notifications.take_losses().into_iter().flatten() {
            if span.last >= observed_at { self.losses.note(LossReason::NotificationOverflow, span); }
        }
        self.opening_loss = self.losses.0.iter().find_map(|(reason, span)|
            (*reason == LossReason::NotificationOverflow).then_some(*span));
    }

    pub fn discard_paused_notifications(&mut self, start: QpcTick, end: QpcTick) -> u64 {
        let windows = self.paused_window_notices(start, end);
        windows.saturating_add(self.clipboard.paused_notices(start, end))
    }

    pub fn take_paused_clipboard_loss(&mut self, receipt: Receipt, end: QpcTick) -> Option<LossEvidence> {
        let span = self.losses.clipboard_before_resume(end)?;
        admitted_gap(LossReason::ClipboardQueue, span, receipt, end)
    }

    pub fn take_paused_window_loss(&mut self, receipt: Receipt, start: QpcTick, end: QpcTick, stopping: bool)
        -> Result<Option<(LossEvidence, u64)>, ProbeError>
    {
        let [foreground, enrichment] = self.notifications.take_losses();
        let deferred = self.losses.take_notification_overflow();
        let (span, suppressed) = paused_window_losses([foreground, enrichment, deferred], start, end, stopping);
        self.opening_loss = span.filter(|loss| !stopping && loss.last >= end);
        #[cfg(feature = "dev-log")]
        if let Some(span) = span {
            crate::devlog::devlog!("pause_loss", "combined={span:?} suppressed={suppressed} opening_loss={} stopping={stopping}", self.opening_loss.is_some());
        }
        let Some(span) = span else { return Ok(None) };
        let Some(count) = std::num::NonZeroU64::new(span.count) else { return Ok(None) };
        let first = receipt.clock.time(span.first.max(receipt.clock.origin_qpc).min(end))?;
        let last = receipt.clock.time(span.last.max(receipt.clock.origin_qpc).min(end))?;
        let evidence = context_gap(LossReason::NotificationOverflow, span, count, first, last);
        Ok(Some((evidence, suppressed)))
    }

    fn paused_window_notices(&mut self, start: QpcTick, end: QpcTick) -> u64 {
        let mut count = 0u64;
        self.future_notices.retain(|notice| {
            retain_after_pause(notice.receipt, start, end, &mut count)
        });
        for notice in self.notifications.drain() {
            if retain_after_pause(notice.receipt, start, end, &mut count) {
                defer_notice(&mut self.future_notices, notice);
            }
        }
        count
    }

    /// Drain the notice ring while an elevated epoch has no open visit, so
    /// that a stale overflow does not reach the next visit (D1). No visit
    /// observes these notices; a ring loss is still counted (C3).
    pub fn discard_unbound_notifications(&mut self) {
        self.opening_loss = None;
        self.notifications.drain().for_each(|_| ());
        if let Some(span) = self.notifications.take_loss() {
            self.losses.note(LossReason::NotificationOverflow, span);
        }
    }

    pub fn resume(&mut self) {
        // These receipts belong to the reopened epoch. Elevated input must see
        // them through its ordinary invalidation path before metadata replay.
        std::mem::swap(&mut self.notifications.resumed, &mut self.future_notices);
        let now = Instant::now();
        self.next_sweep = now;
        self.routes.resume(now);
    }

    pub fn visit(&self) -> Option<Visit> {
        self.timeline.current()
    }

    pub fn activate_elevated(&mut self, binding: VisitBinding, focus: FocusAtReceipt, at: QpcTick) -> Result<Visit, ProbeError> {
        let generation = self.timeline.next_generation()?;
        let foreground = binding.foreground.into();
        let visit = Visit { generation, started_at: at, foreground,
            native: None, uia_blocked: None, elevated: Some((binding, focus)) };
        self.discard_elevated_clipboard(None);
        self.timeline.activate(visit);
        self.elevated = elevated::Observations::default();
        self.queries.focus(visit.generation, Some(visit), Instant::now())?;
        Ok(visit)
    }

    pub fn elevated_invalidation(
        &mut self, binding: VisitBinding, focus: FocusAtReceipt, after: QpcTick, receipt: Receipt,
    ) -> Result<Option<Invalidation>, screen_fix_elevated::Failure> {
        if !self.notifications.running() {
            return Err(screen_fix_elevated::Failure::Witness);
        }
        // The collector opens only after activation and a held read.
        // Pre-activation losses cannot invalidate that later visit.
        let mut invalidation = self.observation_loss(after, None)
            .map(|span| Invalidation::Foreground(span.first.max(after)));
        for notice in self.notifications.drain() {
            let notice = pin_notice(notice, receipt);
            if notice.receipt < after {
                continue;
            }
            let target = notice.window == binding.foreground.window;
            let foreground = matches!(notice.event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH | DISPLAY_CHANGE)
                || (target && notice.object == OBJID_WINDOW && matches!(notice.event, EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE));
            let focus_change = notice.event == EVENT_OBJECT_FOCUS && (notice.thread == 0
                || notice.thread == focus.thread.get() || notice.thread == binding.foreground.thread.get());
            if !foreground && !focus_change {
                // The collector reports the target's own notices.
                if !target {
                    defer_notice(&mut self.future_notices, notice);
                }
                continue;
            }
            let interval = notice_interval(notice, receipt);
            if interval.is_some_and(|(_, latest)| latest < after) { continue; }
            let before = interval.map_or(after, |(lower, _)| lower.min(notice.receipt));
            let found = Invalidation::new(before, foreground);
            invalidation = Some(invalidation.map_or(found, |known| known.merge(found)));
        }
        Ok(invalidation)
    }

    /// Identity resolution, UI Automation and clipboard health (§6.2 rows 14, 15, 17, 18).
    /// None of these conditions fails the context loop (C3).
    fn poll_health(&mut self, at: QpcTick) {
        use crate::package::{diagnostics::{Failure, FailureComponent}, outcome::HealthKind};
        let (unresolved, resolver_lost) = self.approvals.poll();
        if unresolved != 0 {
            self.health.push(ContextHealth { kind: HealthKind::IdentityUnresolved,
                failure: Failure::new(FailureComponent::Context, "Executable path canonicalization", None),
                at, count: Some(unresolved), activity_lost: false });
        }
        let activity_lost = |operation| ContextHealth { kind: HealthKind::AuxiliaryActivityLoss,
            failure: Failure::new(FailureComponent::Context, operation, None), at, count: None, activity_lost: true };
        if resolver_lost {
            self.health.push(activity_lost("Executable identity resolution"));
        }
        if !self.uia_lost && let Some(operation) = self.queries.uia_failure() {
            // One report: no replacement worker is started (ALG §7.1).
            self.uia_lost = true;
            self.health.push(activity_lost(operation));
        }
        if self.clipboard.take_exited() {
            self.health.push(activity_lost("Observe the opt-in clipboard"));
        }
        if self.cursor.take_owner_lost() {
            self.health.push(activity_lost("Publish cursor assets"));
        }
    }

    pub fn poll(&mut self, receipt: Receipt, at: QpcTick, frame_policy: &FramePolicy,
        source: impl FnOnce(crate::protocol::AdmissionEpoch) -> bool) -> Result<Vec<Value>, ProbeError> {
        #[cfg(feature = "dev-log")]
        {
            let mut history = std::mem::take(&mut self.refresh_diagnostics);
            let result = self.poll_inner(receipt, at, frame_policy, source, &mut history.begin());
            self.refresh_diagnostics = history;
            result
        }
        #[cfg(not(feature = "dev-log"))]
        self.poll_inner(receipt, at, frame_policy, source)
    }

    fn poll_inner(&mut self, receipt: Receipt, at: QpcTick, frame_policy: &FramePolicy,
        source: impl FnOnce(crate::protocol::AdmissionEpoch) -> bool,
        #[cfg(feature = "dev-log")] refresh_trace: &mut refresh_diagnostics::Trace<'_>,
    ) -> Result<Vec<Value>, ProbeError> {
        self.poll_health(at);
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("health");
        let origin = receipt.clock;
        if !self.notifications.running() {
            return Err(unavailable("A context notification owner exited unexpectedly"));
        }
        let (notices, lost) = self.take_notices(receipt, at);
        #[cfg(feature = "dev-log")]
        let notice_drained_at = notices.iter().any(|n| matches!(n.event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH))
            .then(|| clock::qpc().ok().and_then(|qpc| origin.time(qpc).ok())).flatten();
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("take_notices");
        let mut output = Vec::new();
        let approval_revision = frame_policy.event_revision();
        let read_before = clock::qpc()?;
        let foreground = self.read_foreground();
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("read_foreground");
        // A foreground notice keeps the approval only when it names a window
        // of the approved process instance: a brief visit to another process
        // between two polls must still end it. The notice window is read now,
        // not at notice time: a window that is gone or reused reads as another
        // process or not at all, and so interrupts, the safe direction.
        let interrupted = notices.iter().any(|notice| match notice.event {
            EVENT_SYSTEM_DESKTOPSWITCH => {
                #[cfg(feature = "dev-log")]
                devlog!("approval_notice", "reason=desktop_switch");
                true
            }
            EVENT_SYSTEM_FOREGROUND => {
                let reason = match foreground.approved {
                    None => Some("foreground_not_approved"),
                    Some(approved) => match read_window(notice.window) {
                        None => Some("notice_window_unreadable"),
                        Some(proof) if proof.process != approved.process => Some("notice_other_process"),
                        Some(proof) if notice.thread != 0 && proof.thread.get() != notice.thread => Some("notice_thread_mismatch"),
                        Some(_) => None,
                    },
                };
                #[cfg(feature = "dev-log")]
                if let Some(reason) = reason { devlog!("approval_notice", "reason={reason}"); }
                reason.is_some()
            },
            _ => false,
        });
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("validate_notices");
        let read_after = clock::qpc()?;
        let observed_at = origin.time(read_after)?;
        let transition = frame_policy.publish_observed_for_source(foreground.approved,
            crate::package::revocation::raw::Read { clock: origin, before: read_before, after: read_after },
            receipt.boundary, interrupted, approval_revision, source);
        #[cfg(feature = "dev-log")]
        {
            let policy_return_at = notice_drained_at.and_then(|_| clock::qpc().ok().and_then(|qpc| origin.time(qpc).ok()));
            refresh_trace.published(notices.len(), lost, interrupted);
            for (index, notice) in notices.iter().enumerate().filter(|(_, n)| matches!(n.event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH)) {
                let source = notice_interval(*notice, receipt).and_then(|(lo, hi)|
                    Some((origin.time(lo).ok()?.0, origin.time(hi).ok()?.0)));
                refresh_trace.notice_latency(index, if notice.event == EVENT_SYSTEM_FOREGROUND { "foreground" } else { "desktop_switch" },
                    source, origin.time(notice.receipt).ok().map(|t| t.0), notice_drained_at.map(|t| t.0),
                    policy_return_at.map(|t| t.0), interrupted, lost);
            }
        }
        if let Some(transition) = transition && crate::devlog::ENABLED {
            Self::log_approval(&foreground, transition, observed_at);
        }
        let now = Instant::now();
        let scan = self.scan_notices(&notices);
        let invalidated = lost != 0 || self.queries.changed() || scan.invalidated;
        let sweep = !self.started || invalidated || now >= self.next_sweep || scan.sweep;
        let display_changed = self.routes.due(now, scan.display);
        let approval_changed = self.timeline.current().map(|visit| visit.foreground) != foreground.approved;
        let foreground_changed = !self.started || approval_changed || foreground.window != self.observed_foreground_window
            || foreground.observed != self.observed_foreground || scan.foreground;
        #[cfg(feature = "dev-log")]
        if foreground_changed {
            devlog!("foreground_boundary",
                "stage=read sweep_us={:?} read_start_us={:?} read_end_us={} observed={} approved={}",
                origin.time(at).ok().map(|t| t.0), origin.time(read_before).ok().map(|t| t.0),
                observed_at.0, foreground.observed.is_some(), foreground.approved.is_some());
        }
        self.observed_foreground_window = foreground.window;
        self.observed_foreground = foreground.observed;
        let hung_sampled = self.hung.poll(now, foreground_changed, foreground.window, &mut self.approvals, &mut output);
        if hung_sampled {
            self.queries.update_hung(&self.hung);
        }
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("scan_and_hung");
        self.routes.refresh(at, &mut output, display_changed);
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("routes");
        if sweep || foreground_changed || hung_sampled {
            let facts = PollFacts { foreground, invalidated, foreground_changed, display_changed };
            let previous = self.timeline.current();
            let verified = self.timeline.swept();
            let approved = self.sweep_foreground(&facts, now, at, origin, &mut output)?;
            if let Some(old) = previous.filter(|visit| !visit.is_elevated())
                && self.timeline.current().is_none_or(|visit| visit.generation != old.generation)
            {
                // A focus-only change affects keys and text, never an unrelated pointer action.
                // UIA has no source timestamp. Bound it by the last verified observation.
                let keys_only = !interrupted && approved.is_some_and(|new| new.process == old.foreground.process);
                let end = self.timeline.focus_boundary().unwrap_or(at);
                if let Some(cut) = ordinary_input_cut(receipt, old, verified, end, &notices, keys_only)? {
                    self.input_cuts.push(cut);
                }
            }
            if foreground_changed {
                let row = self.foreground_row(approved, &facts.foreground, &notices, lost, receipt)?;
                output.push(row);
            }
        }
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("foreground_sweep");
        let process_hung = self.timeline.current().is_some_and(|visit| self.hung.contains(visit.foreground.process));
        output.extend(self.busy_row(process_hung, &notices, false, at, origin));
        output.extend(self.caret_change(&notices, receipt)?);
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("busy_and_caret");
        let cursor_notified = cursor_notified(&notices);
        self.notice_rows(notices, now, at, receipt, &mut output)?;
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("notice_rows");
        self.trailing_locations(now, at, &mut output)?;
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("trailing_locations");
        self.sample_cursor(cursor_notified);
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("cursor_sample");
        self.ime.poll();
        let extras = queries::FocusExtras {
            cursor: self.cursor.current_hint(),
            ime: self.timeline.current().and_then(|visit| self.ime.focus_state(visit.generation)),
        };
        self.queries.poll(now, at, origin, Some(&extras), &mut output);
        #[cfg(feature = "dev-log")]
        refresh_trace.mark("ime_and_queries");
        self.cursor_rows(at, origin, &mut output);
        if let Some(visit) = self.timeline.current() && let Some(state) = self.ime.focus_state(visit.generation)
            && self.last_ime_focus != Some((visit.generation, state))
        {
            self.last_ime_focus = Some((visit.generation, state));
            output.push(json!({ "kind": "ime_state", "generation": visit.generation, "ime": state }));
        }
        self.started = true;
        #[cfg(feature = "dev-log")]
        refresh_trace.finish();
        Ok(output)
    }

    fn observation_loss(&mut self, after: QpcTick, opening: Option<LossSpan>) -> Option<LossSpan> {
        let fresh = self.notifications.take_losses();
        for span in fresh.into_iter().flatten() {
            self.losses.note(LossReason::NotificationOverflow, span);
        }
        relevant_losses([opening, fresh[0], fresh[1]], after)
    }

    /// The deferred and new notices from the admission start through `at`,
    /// and the number lost. A later notice is deferred (C3).
    fn take_notices(&mut self, receipt: Receipt, at: QpcTick) -> (Vec<Notice>, u64) {
        let start = receipt.boundary.qpc;
        let mut notices = Vec::new();
        let opening = self.opening_loss.take();
        let lost = self.observation_loss(start, opening).map_or(0, |span| span.count);
        let mut is_future = |notice: Notice| {
            if notice.receipt < start { return false; }
            if notice.receipt > at { return true; }
            notices.push(notice);
            false
        };
        // Keep future receipts in their existing FIFO, including when a poll
        // finds no new events. Due deferred notices precede newly read ones.
        self.future_notices.retain_mut(|notice| {
            *notice = pin_notice(*notice, receipt);
            is_future(*notice)
        });
        for notice in self.notifications.drain() {
            let notice = pin_notice(notice, receipt);
            if is_future(notice) { defer_notice(&mut self.future_notices, notice); }
        }
        (notices, lost)
    }

    fn read_foreground(&mut self) -> ForegroundRead {
        let foreground = unsafe { GetForegroundWindow() };
        let window = WindowId(foreground as usize as u64);
        let read = WindowProcess::foreground();
        let observed = read.filter(|proof| proof.window == window);
        // IMG-8: a Ghost that verifiably replaced a hung window counts as that
        // window; an unresolved Ghost stays unapproved (C4). The Ghost is
        // recognized by its own window: its owner (DWM) is not readable.
        let replaced = hung::is_ghost(foreground).then(|| self.hung.ghost_original(window)).flatten();
        let candidate = replaced.or(observed);
        let refusal = match candidate {
            None if read.is_none() => Some("foreground_unreadable"),
            None => Some("window_mismatch"),
            Some(proof) if hung::is_ghost(proof.hwnd().0) => Some("hung_ghost"),
            Some(proof) if self.approvals.get(proof.process).is_none() => Some("process_not_approved"),
            Some(proof) if !self.ordinary_process(proof.process) => Some("not_ordinary_process"),
            Some(_) => None,
        };
        let approved = candidate.filter(|_| refusal.is_none());
        ForegroundRead { window, observed, replaced, approved, refusal }
    }

    /// Development log of an approval transition: the failed condition, if
    /// any, whether the process is the previously approved one and, only for
    /// a window of the approved process, its class. Never titles, text or
    /// paths, and nothing about a window of another process.
    fn log_approval(foreground: &ForegroundRead, transition: Transition, at: SessionTimeUs) {
        // The class is read for an approved-process window only, and never for
        // a hung Ghost (A7.5): only without a refusal or on a window mismatch.
        let readable = matches!(foreground.refusal, None | Some("window_mismatch"));
        let class = |window: Option<WindowProcess>| window.filter(|_| readable).map_or_else(String::new, |window| {
            let mut class = [0_u16; 64];
            let length = unsafe { GetClassNameW(window.window.0 as usize as _, class.as_mut_ptr(), class.len() as i32) };
            format!(" class={:?}", String::from_utf16_lossy(&class[..usize::try_from(length).unwrap_or(0).min(class.len())]))
        });
        match transition {
            Transition::Continued => devlog!("approval", "foreground continued same_process window_changed{} at_us={}",
                class(foreground.approved), at.0),
            Transition::Replaced(previous) => {
                let candidate = foreground.replaced.or(foreground.observed);
                let same_process = previous.zip(candidate).map(|(previous, candidate)| previous.process == candidate.process);
                let approved = foreground.approved.or(candidate.filter(|_| same_process == Some(true)));
                devlog!("approval", "foreground {} same_process={same_process:?} previous={}{} at_us={}",
                    foreground.refusal.unwrap_or("approved"), previous.is_some(), class(approved), at.0);
            }
        }
    }

    fn scan_notices(&self, notices: &[Notice]) -> NoticeScan {
        let mut scan = NoticeScan::default();
        for notice in notices {
            match notice.event {
                DISPLAY_CHANGE => scan.display = true,
                SETTINGS_CHANGE => scan.sweep = true,
                EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH => {
                    scan.sweep = true;
                    scan.invalidated = true;
                    scan.foreground = true;
                }
                EVENT_OBJECT_FOCUS => {
                    // Ignore an unrelated process's focus event only if the
                    // native owner thread is known to differ.
                    if self.timeline.current().is_none_or(|visit| notice.thread == 0
                        || Some(notice.thread) == visit.native.map(|native| native.focus.thread.get())
                        || notice.thread == visit.foreground.thread.get())
                    {
                        scan.sweep = true;
                        scan.invalidated = true;
                    }
                }
                EVENT_OBJECT_IME_CHANGE | EVENT_OBJECT_IME_HIDE | EVENT_OBJECT_IME_SHOW => {
                    scan.sweep = true;
                }
                _ => {}
            }
        }
        scan
    }

    /// Verify the foreground, replace the visit when it changed and update
    /// the suppression intervals. Returns the verified approved foreground.
    fn sweep_foreground(
        &mut self, facts: &PollFacts, now: Instant, at: QpcTick, origin: ClockOrigin, output: &mut Vec<Value>,
    ) -> Result<Option<WindowProcess>, ProbeError> {
        let ForegroundRead { observed, replaced, approved, .. } = facts.foreground;
        self.next_sweep = now + WINDOW_REFRESH;
        // The desktop can change while the top-level sweep is running.
        // Recheck before the snapshot establishes a new ordinary visit.
        let current = WindowProcess::foreground();
        let verified = approved.filter(|proof| (current == Some(*proof) || replaced == Some(*proof) && current == observed)
            && !hung::is_ghost(proof.hwnd().0));
        if approved != verified {
            self.observed_foreground_window = WindowId(0);
        }
        let ended = self.replace_visit(verified, facts.invalidated, now, output)?;
        if let Some(visit) = self.timeline.current()
            && (facts.foreground_changed || !self.routes.has_visit_geometry() || facts.display_changed)
        {
            self.observe_visit_geometry(visit, at)?;
        }
        self.update_suppression(observed, ended, at, origin)?;
        // Notices through `at` were processed and the reads above followed it.
        self.timeline.mark_swept(at);
        Ok(verified)
    }

    /// Start a new visit when the verified foreground, its focus or its
    /// readability changed. Returns the last verification of the ended visit.
    fn replace_visit(
        &mut self, approved: Option<WindowProcess>, invalidated: bool, now: Instant, output: &mut Vec<Value>,
    ) -> Result<Option<QpcTick>, ProbeError> {
        let native = approved.and_then(FocusSnapshot::read);
        let uia_blocked = approved.and_then(|proof| self.hung.blocked(proof.process));
        let old = self.timeline.current()
            .map(|visit| (visit.foreground, visit.native.map(|native| (native.focus, native.hung)), visit.uia_blocked));
        let new = approved.map(|proof| (proof, native.map(|native| (native.focus, native.hung)), uia_blocked));
        if !invalidated && old == new {
            if let Some(visit) = self.timeline.current_mut() {
                visit.native = native;
            }
            return Ok(None);
        }
        let generation = self.timeline.next_generation()?;
        let stamp = clock::qpc()?;
        self.discard_elevated_clipboard(None);
        let ended = self.timeline.replace(approved.map(|foreground| Visit {
            generation, started_at: stamp, foreground, native, uia_blocked, elevated: None,
        }), stamp);
        let current = self.timeline.current();
        self.queries.focus(generation, current, now)?;
        self.ime.focus_changed(current);
        self.routes.forget_visit();
        if let Some(visit) = current {
            output.push(json!({
                "kind": "keyboard_layout", "generation": visit.generation,
                "layout": visit.native.map(|value| value.focus.keyboard_layout),
            }));
        }
        Ok(ended)
    }

    /// C5: an unapproved or unknown foreground opens a suppression interval
    /// at the last verification of the visit before it; a new visit ends it.
    fn update_suppression(
        &mut self, observed: Option<WindowProcess>, ended: Option<QpcTick>, at: QpcTick, origin: ClockOrigin,
    ) -> Result<(), ProbeError> {
        let open = self.suppressions.last().is_some_and(|interval| interval.end.is_none());
        match self.timeline.current() {
            None if !open => {
                let start = origin.time(ended.unwrap_or(self.timeline.swept().unwrap_or(at)))?;
                let reason = self.suppression_reason(observed);
                if self.suppressions.len() == SUPPRESSION_LIMIT {
                    if let Some(last) = self.suppressions.last_mut() { last.end = None; }
                } else {
                    self.suppressions.push(Suppression { start, end: None, reason, input: 0 });
                    #[cfg(feature = "dev-log")]
                    {
                        let basis = if ended.is_some() { "verified" }
                            else if self.timeline.swept().is_some() { "previous_sweep" } else { "current_sweep" };
                        devlog!("foreground_boundary",
                            "stage=suppression start_us={} basis={} sweep_us={:?} visit_end_us={:?}",
                            start.0, basis, origin.time(at).ok().map(|t| t.0),
                            ended.and_then(|_| self.timeline.focus_boundary()).and_then(|q| origin.time(q).ok()).map(|t| t.0));
                    }
                }
            }
            Some(visit) if open => if let Some(last) = self.suppressions.last_mut() {
                last.end = Some(origin.time(visit.started_at)?.max(last.start));
            },
            _ => {}
        }
        Ok(())
    }

    fn suppression_reason(&mut self, observed: Option<WindowProcess>) -> SuppressionReason {
        let Some(proof) = observed else { return SuppressionReason::UnknownForeground; };
        if self.approvals.get(proof.process).is_none() {
            return SuppressionReason::NonApprovedApp;
        }
        match self.access(proof.process) {
            Err(AccessUnknown::Ineligible) => SuppressionReason::IneligibleToken,
            Ok(screen_fix_elevated::ForegroundAccess::Elevated) => SuppressionReason::ElevatedSourceUnavailable,
            _ => SuppressionReason::NonApprovedApp,
        }
    }

    fn foreground_row(
        &mut self, approved: Option<WindowProcess>, foreground: &ForegroundRead, notices: &[Notice], lost: u64,
        receipt: Receipt,
    ) -> Result<Value, ProbeError> {
        let mut row = approved.and_then(|proof| self.window_row(proof, WindowRowKind::Foreground))
            .unwrap_or_else(|| json!({ "kind": WindowRowKind::Foreground, "approved": false }));
        if foreground.replaced.is_some() && foreground.replaced == approved {
            row["ghost_replacement"] = json!(true);
        }
        // The foreground snapshot is obtained during this pass. A
        // missing or mismatched notice cannot supply its tick.
        if lost == 0
            && let Some(proof) = foreground.observed
            && let Some(notice) = notices.iter()
                .filter(|notice| notice.event == EVENT_SYSTEM_FOREGROUND)
                .max_by_key(|notice| notice.receipt)
            && notice.window == proof.window
            && (notice.thread == 0 || notice.thread == proof.thread.get())
        {
            add_win_event_timing(&mut row, *notice, receipt)?;
        }
        Ok(row)
    }

    /// The current classification target; `None` while it is pending.
    fn classified_target(&self) -> Option<TextTarget> {
        match self.queries.classification() {
            Classification::Resolved(target, _) => Some(target),
            Classification::Pending => None,
        }
    }

    /// An `app_busy` row when the busy hint of the current visit changed.
    fn busy_row(
        &mut self, process_hung: bool, notices: &[Notice], scoped: bool, at: QpcTick, origin: ClockOrigin,
    ) -> Option<Value> {
        let target = self.classified_target();
        self.busy.refresh(self.timeline.current(), process_hung, target, notices, scoped, at, origin)
            .map(|change| json!({ "kind": "app_busy", "approved": change.is_some(), "hint": change }))
    }

    /// A `caret` row for the latest caret notice of the current editable focus.
    fn caret_change(&self, notices: &[Notice], receipt: Receipt) -> Result<Option<Value>, ProbeError> {
        if let Some(visit) = self.timeline.current()
            && matches!(self.queries.classification(), Classification::Resolved(TextTarget::Editable, Some(_)))
            && let Some(focus) = visit.native
            && let Some(notice) = notices.iter().filter(|notice| {
                notice.object == OBJID_CARET as i32 && notice.receipt >= visit.started_at
                    && notice.thread == focus.focus.thread.get()
                    && (Some(notice.window) == focus.caret_window || notice.window == focus.focus.window)
                    && matches!(notice.event, EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_LOCATIONCHANGE)
            }).max_by_key(|notice| notice.receipt)
            && self.confirm_focus(visit)
            && let Some(native) = FocusSnapshot::read(visit.foreground)
        {
            return caret_row(visit, *notice, native, receipt).map(Some);
        }
        Ok(None)
    }

    /// Window hint and window rows for the notices of this poll.
    fn notice_rows(
        &mut self, notices: Vec<Notice>, now: Instant, at: QpcTick, receipt: Receipt, output: &mut Vec<Value>,
    ) -> Result<(), ProbeError> {
        for notice in notices {
            let hint = match notice.event {
                EVENT_SYSTEM_MINIMIZESTART => Some("minimize_start"),
                EVENT_SYSTEM_MINIMIZEEND => Some("minimize_end"),
                EVENT_SYSTEM_SWITCHSTART => Some("switch_start"),
                EVENT_SYSTEM_SWITCHEND => Some("switch_end"),
                EVENT_OBJECT_IME_SHOW => Some("ime_show"),
                EVENT_OBJECT_IME_HIDE => Some("ime_hide"),
                EVENT_OBJECT_IME_CHANGE => Some("ime_change"),
                _ => None,
            };
            if let Some(hint) = hint {
                // Typed hint records name a window only when it is approved (C4).
                let approved = read_window(notice.window).filter(|proof| self.approvals.get(proof.process).is_some());
                let mut row = json!({ "kind": "window_hint", "hint": hint, "approved": approved.is_some(),
                    "window": approved.map(|proof| proof.window) });
                add_win_event_timing(&mut row, notice, receipt)?;
                output.push(row);
                continue;
            }
            if notice.object != OBJID_WINDOW || notice.window.0 == 0 {
                continue;
            }
            if notice.event == EVENT_OBJECT_DESTROY {
                self.location.forget(notice.window);
                continue;
            }
            let Some(kind) = window_event_kind(notice.event) else { continue };
            if kind == WindowRowKind::WindowLocation && self.location.defer(notice.window, now) {
                continue;
            }
            // The notification callback keeps only top-level windows (CTX-1).
            let Some(proof) = read_window(notice.window) else { continue };
            if notice.thread != 0 && proof.thread.get() != notice.thread {
                continue;
            }
            if let Some(mut row) = self.window_row(proof, kind) {
                if kind == WindowRowKind::WindowLocation
                    && let Some(visit) = self.timeline.current().filter(|visit| visit.foreground == proof)
                {
                    self.observe_visit_geometry(visit, at)?;
                }
                add_win_event_timing(&mut row, notice, receipt)?;
                row["source_event_tick_ms"] = json!(notice.source_tick);
                if kind == WindowRowKind::WindowLocation {
                    self.location.rate(notice.window, now);
                }
                output.push(row);
            }
        }
        Ok(())
    }

    /// Trailing edge of the location rate limit: one re-read per dropped burst (C4).
    fn trailing_locations(&mut self, now: Instant, at: QpcTick, output: &mut Vec<Value>) -> Result<(), ProbeError> {
        for window in self.location.due(now) {
            let Some(proof) = read_window(window) else { continue };
            if let Some(mut row) = self.window_row(proof, WindowRowKind::WindowLocation) {
                if let Some(visit) = self.timeline.current().filter(|visit| visit.foreground == proof) {
                    self.observe_visit_geometry(visit, at)?;
                }
                row["trailing"] = json!(true);
                self.location.rate(window, now);
                output.push(row);
            }
        }
        Ok(())
    }

    pub fn paused_cursor_rows(&mut self, cutoff: QpcTick, origin: ClockOrigin) -> Vec<Value> {
        let mut rows = Vec::new();
        self.cursor_rows(cutoff, origin, &mut rows);
        rows
    }

    /// Cursor changes received through `at` as rows; a later one stays staged.
    fn cursor_rows(&mut self, at: QpcTick, origin: ClockOrigin, rows: &mut Vec<Value>) {
        let mut changes = std::mem::take(&mut self.cursor_completions);
        changes.extend(self.cursor.results());
        for change in changes {
            if change.received() <= at {
                rows.push(change.row(origin));
            } else {
                self.stage_cursor(change);
            }
        }
    }

    /// Stage a cursor change; one beyond the bound is a counted loss (C3).
    fn stage_cursor(&mut self, change: cursor::Completion) {
        stage_latest(&mut self.cursor_completions, CURSOR_STAGING_LIMIT, change);
    }

    /// Stop can interrupt a poll before its normal loss publication.
    pub fn closing_losses(&mut self, receipt: Receipt, cutoff: QpcTick) -> Vec<LossEvidence> {
        self.losses.close_pending(self.notifications.take_losses(), cutoff);
        self.take_losses(receipt, cutoff)
    }

    /// Context losses through `at`, retaining earlier window loss ranges (C3).
    pub fn take_losses(&mut self, receipt: Receipt, at: QpcTick) -> Vec<LossEvidence> {
        std::mem::take(&mut self.losses.0).into_iter().filter_map(|(reason, span)| {
            admitted_gap(reason, span, receipt, at)
        }).collect()
    }

    /// Count one suppressed input record at `at` into its suppression interval (C5).
    pub fn count_suppressed(&mut self, at: SessionTimeUs) {
        if let Some(interval) = self.suppressions.iter_mut().rev()
            .find(|interval| interval.start <= at && interval.end.is_none_or(|end| at < end))
        {
            interval.input = interval.input.saturating_add(1);
        }
    }

    /// Suppression intervals that ended at or before `ready`. A closing
    /// boundary at `close` ends the open interval and takes every interval.
    pub fn take_suppressions(
        &mut self, ready: Option<SessionTimeUs>, close: Option<SessionTimeUs>,
    ) -> Vec<Suppression> {
        if let Some(close) = close && let Some(last) = self.suppressions.last_mut() && last.end.is_none() {
            last.end = Some(close.max(last.start));
        }
        let due = self.suppressions.iter().take_while(|interval| interval.end
            .is_some_and(|end| close.is_some() || ready.is_some_and(|ready| end <= ready))).count();
        self.suppressions.drain(..due).collect()
    }

    /// Context health conditions since the last call (C3).
    pub fn take_health(&mut self) -> Vec<ContextHealth> {
        std::mem::take(&mut self.health)
    }

    pub fn note_approved_input(&mut self, generation: FocusGeneration, at: QpcTick) {
        self.busy.activity(generation, at);
        self.clipboard.note_activity(generation, at);
    }

    pub fn input_settings(&self) -> InputSettings {
        settings::read()
    }

    pub fn note_held_buttons(&mut self, held: bool) {
        self.busy.buttons(held);
    }

    pub fn fixture_save_proof(&mut self, executable: &crate::config::ExecutableIdentity, at: QpcTick)
        -> Option<(ForegroundAtReceipt, Option<VisitBinding>)>
    {
        let visit = self.confirmed_visit(at)?;
        if self.approvals.get_at(visit.foreground.process, at)? != executable {
            return None;
        }
        Some((visit.receipt_proof(), visit.elevated_binding()))
    }

    /// The current visit, if it started by `at` and is still confirmed: no
    /// pending focus change, the same foreground and, for an elevated visit,
    /// input certified past `at` and the same focus.
    fn confirmed_visit(&self, at: QpcTick) -> Option<Visit> {
        let visit = self.timeline.current().filter(|visit| visit.started_at <= at)?;
        let confirmed = !self.queries.changed() && WindowProcess::foreground() == Some(visit.foreground)
            && (!visit.is_elevated() || self.has_certified_elevated_input(visit, at) && self.confirm_focus(visit));
        confirmed.then_some(visit)
    }

    pub fn save_geometry(&self, monitor: MonitorId, at: QpcTick) -> Option<GeometryId> {
        self.routes.save_geometry(monitor, at)
    }

    pub fn checkpoint_context(&self, at: QpcTick, source: Option<VisitBinding>) -> Option<SaveWindowContext> {
        let visit = self.confirmed_visit(at).filter(|visit| visit.elevated_binding() == source)?;
        let geometries = self.routes.visit_geometries(visit.generation, at);
        let busy = self.busy.current().filter(|hint| hint.generation == visit.generation)
            .map_or(BusyLevel::Clear, |hint| hint.level);
        Some(SaveWindowContext { window: visit.foreground.window, focus: visit.generation,
            geometries: BoundedList::new(geometries).ok()?, busy })
    }

    pub fn poll_clipboard(&mut self, receipt: Receipt, now: QpcTick) -> Vec<Value> {
        if !self.clipboard.stage_notices() { return Vec::new(); }
        let current = self.timeline.current();
        let safe = current.filter(|visit| self.queries.clipboard_safe() && visit.clipboard_focus_is_current());
        self.clipboard.poll(safe, current, || self.queries.clipboard_guard(), receipt, now, &mut self.losses)
    }

    pub fn approve_receipt(
        &mut self, proof: ForegroundAtReceipt, native_receipt: QpcTick, first: QpcTick,
    ) -> Option<ReceiptFocus> {
        let original = native_receipt.min(first);
        let current = self.timeline.current();
        if let Some(visit) = current.filter(|visit| visit.elevated.is_some()) {
            if visit.receipt_proof() != proof || original < visit.started_at
                || !self.has_certified_elevated_input(visit, native_receipt.max(first))
            {
                return None;
            }
            return Some(self.classify_receipt(visit, proof));
        }
        self.approvals.get_at(proof.process, original)?;
        if !self.ordinary_process(proof.process) { return None; }
        let Some(visit) = current.filter(|visit| visit.receipt_proof() == proof && visit.started_at <= original
            && !self.queries.changed()) else {
            return Some(self.timeline.historical(proof, original, native_receipt.max(first)));
        };
        Some(self.classify_receipt(visit, proof))
    }

    /// A receipt in the current `visit`: a password focus at the receipt, or
    /// the visit's classification.
    fn classify_receipt(&self, visit: Visit, proof: ForegroundAtReceipt) -> ReceiptFocus {
        if proof.focus.is_some_and(|focus| focus.password_style == Some(true)) {
            return ReceiptFocus::Classified(visit, TextTarget::Password, None);
        }
        match self.queries.classification() {
            Classification::Pending => ReceiptFocus::Pending(visit),
            Classification::Resolved(target, completed) => ReceiptFocus::Classified(visit, target, completed),
        }
    }

    /// Confirmed TextEdit commits, and typed input losses for every commit
    /// that could not be confirmed inside the admission (I7), including the
    /// commit losses of an elevated visit and its collector's TextEdit gaps.
    /// Commits come only from editable, non-password fields, so the losses
    /// are ordinary.
    pub fn take_confirmed_text(&mut self, receipt: Receipt, now: QpcTick) -> (Vec<ConfirmedText>, Vec<LossEvidence>) {
        use screen_fix_native_observation::uia_commits::CommitLossReason;
        let visit = self.timeline.current();
        let elevated = visit.is_some_and(Visit::is_elevated).then(|| self.take_elevated_text(now));
        let mut lost: Vec<_> = std::mem::take(&mut self.text_losses.0).into_iter()
            .filter_map(|(reason, span)| text_loss(receipt, reason, span)).collect();
        if let Some(confirmed) = elevated {
            return (confirmed, lost);
        }
        let mut lose = |reason, span| lost.extend(text_loss(receipt, reason, span));
        for loss in self.queries.commit_losses() {
            let reason = match loss.reason {
                CommitLossReason::Capacity => LossReason::CommitCapacity,
                CommitLossReason::TooLong => LossReason::CommitTooLong,
                CommitLossReason::Parts => LossReason::CommitParts,
                CommitLossReason::Rejected => LossReason::CommitRejected,
                CommitLossReason::Stale => LossReason::LateCommit,
            };
            lose(reason, loss.span);
        }
        let mut commits = std::mem::take(&mut self.future_text);
        commits.extend(self.queries.commits());
        let mut confirmed = Vec::new();
        for commit in commits {
            let Some(visit) = visit.filter(|visit| visit.generation == commit.generation) else {
                lose(LossReason::LateCommit, LossSpan::at(commit.receipt));
                continue;
            };
            if commit.receipt > now {
                stage_latest(&mut self.future_text, FUTURE_COMMIT_LIMIT, commit);
                continue;
            }
            if commit.receipt < visit.started_at || !self.queries.accepts_commit(commit.generation, commit.revision)
                || !self.confirm_focus(visit)
            {
                lose(LossReason::LateCommit, LossSpan::at(commit.receipt));
                continue;
            }
            confirmed.push(ConfirmedText {
                visit, revision: commit.revision, source_read: None, callback_at: commit.receipt, observed_at: now,
                text: commit.text, valid: commit.valid,
            });
        }
        (confirmed, lost)
    }

    pub fn confirm_text(&self, text: &ConfirmedText) -> bool {
        self.timeline.current().is_some_and(|visit| visit.generation == text.visit.generation)
            && text.source_read.map_or_else(
                || self.queries.accepts_commit(text.visit.generation, text.revision),
                |read| self.queries.accepts_remote_commit(read, text.callback_at),
            ) && self.confirm_focus(text.visit)
    }

    pub fn ime_for_key(
        &mut self, visit: Visit, key: RequestId, original_qpc: QpcTick, max_wait: Duration, remaining: Duration,
    ) -> Option<ImeState> {
        if !self.confirm_focus(visit) {
            return Some(ImeState::Unknown);
        }
        if visit.elevated.is_some() {
            self.elevated_ime_for_key(key, original_qpc, max_wait)
        } else {
            self.ime.key_state(visit, key, remaining)
        }
    }

    pub fn confirm_focus(&self, visit: Visit) -> bool {
        if let Some((binding, focus)) = visit.elevated {
            return self.timeline.current().is_some_and(|current| current.elevated == Some((binding, focus)))
                && WindowProcess::foreground() == Some(visit.foreground)
                && elevated_focus_matches(visit.foreground, focus);
        }
        !self.queries.changed() && self.hung.blocked(visit.foreground.process).is_none()
            && WindowProcess::foreground() == Some(visit.foreground)
            && FocusSnapshot::read(visit.foreground).is_some_and(|native|
                !native.hung && visit.native.is_some_and(|expected| native.focus == expected.focus))
            && !self.queries.changed()
    }

    pub fn focus_end(&self, generation: FocusGeneration, clock: ClockOrigin) -> Option<SessionTimeUs> {
        self.timeline.focus_end(generation, clock)
    }

    /// Attribute a hook-only receipt `at` (remediation §6.4).
    pub fn hook_receipt(&self, at: QpcTick, clock: ClockOrigin) -> HookReceipt {
        self.timeline.hook_receipt(at, clock)
    }

    /// Drop ended visits that can no longer attribute an unpublished receipt.
    pub fn prune_visits(&mut self, published: SessionTimeUs, clock: ClockOrigin, keep: Option<FocusGeneration>) {
        self.timeline.prune(published, clock, keep);
    }

    pub fn focus_boundary(&self) -> Option<QpcTick> {
        self.timeline.focus_boundary()
    }

    pub fn is_current(&self, proof: ForegroundAtReceipt, generation: Option<FocusGeneration>) -> bool {
        self.timeline.current().is_some_and(|visit| visit.receipt_proof() == proof && generation == Some(visit.generation))
    }

    pub async fn finish_cursor(&mut self, cutoff: QpcTick, origin: ClockOrigin, wait: &std::cell::Cell<Duration>) -> Vec<Value> {
        let mut completions = std::mem::take(&mut self.cursor_completions);
        completions.extend(self.cursor.close(wait).await);
        completions.into_iter().filter(|completion| completion.received() <= cutoff)
            .map(|completion| completion.row(origin)).collect()
    }

    pub fn sample_cursor(&mut self, force: bool) {
        let visit = self.timeline.current();
        let selected = self.routes.routable();
        let approvals = &mut self.approvals;
        let change = self.cursor.sample(force, |point| {
            visit.is_some() && selected.iter().any(|geometry| geometry.bounds.contains(point))
                && uia::window_at(point).is_some_and(|window| approvals.get(window.process).is_some())
        });
        if let Some(change) = change {
            self.stage_cursor(change);
        }
    }

    /// See `DisplayRoutes::take_unselected_change`.
    pub fn take_unselected_change(&mut self) -> Option<bool> {
        self.routes.take_unselected_change()
    }

    pub fn pointer_route_at(&self, point: PhysicalPoint, at: QpcTick) -> (Evidence<MonitorId>, Evidence<GeometryId>) {
        self.routes.pointer_route_at(point, at)
    }

    pub fn window_routes_at(&self, proof: ForegroundAtReceipt, at: QpcTick) -> routes::WindowRoutes {
        self.routes.window_routes_at(self.timeline.current(), proof, at)
    }

    fn observe_visit_geometry(&mut self, visit: Visit, lower_bound: QpcTick) -> Result<(), ProbeError> {
        let bounds = WindowMetadata::read(visit.foreground, &self.scrubber).and_then(|snapshot| snapshot.bounds);
        let measured = clock::qpc()?.max(lower_bound);
        self.routes.observe_bounds(visit, bounds, measured);
        Ok(())
    }

    pub fn pointer_query(
        &mut self, point: PhysicalPoint, geometry: GeometryId, origin: ClockOrigin, at: QpcTick, action_at: Option<QpcTick>,
    ) -> Result<Option<PointerLink>, ProbeError> {
        if self.routes.point_geometry(point) != Some(geometry) { return Ok(None); }
        let Some(visit) = self.timeline.current() else { return Ok(None); };
        let Some(window) = uia::window_at(point).filter(|window| self.approvals.get(window.process).is_some()) else {
            self.queries.deny_pointer();
            return Ok(None);
        };
        let Some(root) = uia::window_root(window) else { return Ok(None); };
        let backend = if self.ordinary_process(window.process) {
            PointerBackend::Ordinary
        } else if visit.elevated.is_some() {
            if window == visit.foreground {
                PointerBackend::Elevated(None)
            } else {
                self.secondary_claim(window).map_or(PointerBackend::Unavailable,
                    |claim| PointerBackend::Elevated(Some(claim)))
            }
        } else {
            PointerBackend::Unavailable
        };
        self.queries.pointer(point, geometry, visit, window, root, backend, self.hung.blocked(window.process), origin, at, action_at)
    }

    fn window_row(&mut self, proof: WindowProcess, kind: WindowRowKind) -> Option<Value> {
        if hung::is_ghost(proof.hwnd().0) { return None; }
        let identity = self.approvals.get(proof.process)?;
        if !self.ordinary_process(proof.process) { return None; }
        // An identity change during the read gets one re-read; an approved
        // window whose metadata still cannot be read stays approved (C4).
        let Some(window) = WindowMetadata::read(proof, &self.scrubber).or_else(|| WindowMetadata::read(proof, &self.scrubber)) else {
            return Some(unreadable_window_row(kind, proof));
        };
        Some(self.window_evidence_row(proof, identity, kind, window))
    }

    /// A window row with the PDF foreground fields (D-1): `pid`, `exe`, `rect`,
    /// `monitor`, `product`, `version`, `version_string`, `title` and `class`.
    fn window_evidence_row(
        &self, proof: WindowProcess, identity: &crate::config::ExecutableIdentity,
        kind: WindowRowKind, window: WindowMetadata,
    ) -> Value {
        let version = self.executable_versions.0.iter().find(|(executable, _)| executable == identity)
            .and_then(|(_, version)| version.as_ref());
        let geometry = window.bounds.and_then(|bounds| self.routes.only_geometry(bounds));
        json!({
            "kind": kind, "approved": true, "window": proof.window, "pid": proof.process.pid,
            "exe": self.scrubber.scrub(identity.executable(), 4096),
            "product": version.and_then(|version| version.product.as_ref()),
            "version": version.and_then(|version| version.version.as_ref()),
            "version_string": version.and_then(|version| version.version_string.as_ref()),
            "version_observation": "approved_file_at_startup",
            "rect": window.bounds, "monitor": geometry.map(|geometry| geometry.monitor), "geometry": geometry,
            "dpi": window.dpi, "dpi_awareness": window.dpi_awareness,
            "class": window.class, "title": window.title,
            "metadata_observed_at_read": true,
        })
    }

    pub fn ordinary_process(&mut self, proof: ProcessInstance) -> bool {
        self.foreground_access(proof) == Some(screen_fix_elevated::ForegroundAccess::Ordinary)
    }

    /// The Recorder's access to a receipt-time foreground process. `None`
    /// when the process cannot be classified (it exited, or its image or
    /// token could not be read).
    pub fn foreground_access(&mut self, proof: ProcessInstance) -> Option<screen_fix_elevated::ForegroundAccess> {
        self.access(proof).ok()
    }

    /// The Recorder's access to `proof`, cached for `ACCESS_RECHECK`.
    fn access(&mut self, proof: ProcessInstance) -> Result<screen_fix_elevated::ForegroundAccess, AccessUnknown> {
        use screen_fix_elevated::{Failure, foreground_access};
        use crate::protocol::{TokenIdentityCheck as Check, TokenSubject as Subject};
        let now = Instant::now();
        self.ordinary_access.retain(|(_, expires, _)| *expires > now);
        if let Some((_, _, access)) = self.ordinary_access.iter().find(|(process, _, _)| *process == proof) {
            return *access;
        }
        let access = ProcessHandle::open_instance(proof)
            .and_then(|process| process.image_path())
            .ok_or(AccessUnknown::Unclassified)
            .and_then(|image| foreground_access(proof, &image).map_err(|failure| match failure {
                Failure::TokenIdentity(identity) if matches!(identity.subject, Subject::Foreground | Subject::ForegroundLinkedToken)
                    && matches!(identity.check, Check::ProtectedProcess | Check::DifferentSession | Check::DifferentUser
                        | Check::DifferentLogon | Check::SystemAccount | Check::UnsupportedIntegrity
                        | Check::UnsupportedSplitPair | Check::LinkedLogonMismatch) => AccessUnknown::Ineligible,
                _ => AccessUnknown::Unclassified,
            }));
        if self.ordinary_access.len() == ACCESS_CACHE_LIMIT { self.ordinary_access.pop_front(); }
        self.ordinary_access.push_back((proof, now + ACCESS_RECHECK, access));
        access
    }
}

fn project_notice(notice: Notice, anchor: Option<crate::protocol::MessageTickAnchor>,
    frequency: crate::protocol::QpcFrequency) -> Option<(QpcTick, QpcTick)> {
    clock::message_tick_interval(anchor?, frequency, CoarseTime::windows_message(notice.source_tick?))
}

/// A failed first projection is final too. Never reinterpret a deferred notice.
fn pin_notice(mut notice: Notice, receipt: Receipt) -> Notice {
    if notice.timing.is_none() {
        let anchor = receipt.tick_anchor;
        let interval = project_notice(notice, anchor, receipt.clock.qpc_frequency);
        notice.timing = Some(crate::protocol::ipc::elevated::WindowTiming { anchor, interval });
    }
    notice
}

fn ordinary_input_cut(receipt: Receipt, old: Visit, verified: Option<QpcTick>, end: QpcTick,
    notices: &[Notice], keys_only: bool,
) -> Result<Option<crate::package::journal::InputRange>, crate::protocol::ClockRangeError> {
    let fallback = verified.unwrap_or(old.started_at).max(old.started_at);
    let first = notices.iter().filter(|n| match n.event {
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH => true,
        EVENT_OBJECT_FOCUS => keys_only && (n.thread == 0 || n.thread == old.foreground.thread.get()
            || old.native.is_some_and(|native| native.focus.thread.get() == n.thread)),
        _ => false,
    }).map(|n| notice_interval(*n, receipt).map_or(fallback, |(lo, _)| lo.min(n.receipt)))
        .min().unwrap_or(fallback).max(old.started_at).max(receipt.boundary.qpc);
    if first >= end { return Ok(None); }
    Ok(Some(crate::package::journal::InputRange {
        epoch: receipt.boundary.epoch, keys_only, start: receipt.clock.time(first)?,
        end: SessionTimeUs(receipt.clock.time(QpcTick(end.0 - 1))?.0.saturating_add(1)),
    }))
}

fn notice_interval(notice: Notice, receipt: Receipt) -> Option<(QpcTick, QpcTick)> {
    pin_notice(notice, receipt).timing?.interval
}

fn add_win_event_timing(row: &mut Value, notice: Notice, receipt: Receipt) -> Result<(), ProbeError> {
    let Some(tick) = notice.source_tick else { return Ok(()); };
    let received = receipt.clock.time(notice.receipt)?;
    let coarse = CoarseTime::windows_message(tick);
    let anchor = pin_notice(notice, receipt).timing.and_then(|t| t.anchor);
    let late = clock::message_tick_estimate(receipt.clock, anchor, coarse)
        .map(|estimate| estimate.is_late(received));
    // The observation uses the poll receipt. The callback receipt remains
    // independently available, including when notifications arrive out of order.
    row["win_event_recv_t_us"] = json!(received);
    MessageTick::new(Some(coarse), late).write(row).map_err(|_| unavailable("Encode the WinEvent timing of a context row"))
}

/// The row of an approved window whose metadata cannot be read (C4).
fn unreadable_window_row(kind: WindowRowKind, proof: WindowProcess) -> Value {
    json!({ "kind": kind, "approved": true, "window": proof.window, "pid": proof.process.pid, "metadata": "unavailable" })
}

/// Preserve native receipts even if the journal admission clips the session-time range.
pub(super) fn admitted_gap(reason: LossReason, span: LossSpan, receipt: Receipt, at: QpcTick) -> Option<LossEvidence> {
    // A window loss can arrive after Resume. The context ledger retains its
    // original range even if it belongs entirely to the previous interval.
    let floor = if reason == LossReason::NotificationOverflow { receipt.clock.origin_qpc } else { receipt.boundary.qpc };
    let last = span.last.min(at);
    #[cfg(feature = "dev-log")]
    if matches!(reason, LossReason::NotificationOverflow | LossReason::ClipboardQueue) {
        let delivery = if span.last < receipt.boundary.qpc { "late_before_open" }
            else if span.first < receipt.boundary.qpc { "crossing_open" } else { "current" };
        crate::devlog::devlog!("pause_gap", "reason={reason:?} source={span:?} delivery={delivery} opening={:?} at={at:?} floor={floor:?} before_floor={}",
            receipt.boundary.qpc, last < floor);
    }
    if last < floor { return None; }
    let first = receipt.clock.time(span.first.max(floor).min(last)).ok()?;
    let last = receipt.clock.time(last).ok()?;
    Some(context_gap(reason, span, std::num::NonZeroU64::new(span.count)?, first, last))
}

fn context_gap(reason: LossReason, span: LossSpan, count: std::num::NonZeroU64,
    first: SessionTimeUs, last: SessionTimeUs) -> LossEvidence
{
    use crate::package::outcome::{LossCount, LossRange, LossScope};
    LossEvidence { reason, producer: None, count: LossCount::Known(count),
        scope: LossScope::Ordinary(LossRange { first_t_us: first, last_t_us: last,
            source_seq: None, qpc: Some([span.first, span.last]) }) }
}

// A loss ending before observation started hid none of its notices.
// Exclude it before combining sources so it cannot move the cut earlier.
fn relevant_losses(spans: [Option<LossSpan>; 3], after: QpcTick) -> Option<LossSpan> {
    spans.into_iter().flatten().filter(|span| span.last >= after)
        .reduce(|mut first, second| { first.merge(second); first })
}

fn paused_window_losses(losses: [Option<LossSpan>; 3], start: QpcTick, end: QpcTick, stopping: bool) -> (Option<LossSpan>, u64) {
    let mut suppressed = 0u64;
    #[cfg(feature = "dev-log")]
    for (name, source) in ["foreground", "enrichment", "deferred"].into_iter().zip(losses) {
        let Some(span) = source else { continue };
        let position = if span.last < start { "before" }
            else if span.first >= end { "after" }
            else if span.first < start && span.last >= end { "cross_both" }
            else if span.first < start { "cross_start" }
            else if span.last >= end { "cross_end" } else { "inside" };
        crate::devlog::devlog!("pause_loss", "source={name} span={span:?} start={start:?} end={end:?} position={position} stopping={stopping} included={} contribution={}",
            !stopping || span.first <= end, paused_loss_count(span, start, end));
    }
    // Match close_pending on paused Stop. A source wholly beyond Stop cannot
    // extend an earlier gap. A crossing span is indivisible, even at Stop.
    let combined = losses.into_iter().flatten().filter(|span| !stopping || span.first <= end).map(|span| {
        suppressed = suppressed.saturating_add(paused_loss_count(span, start, end));
        span
    }).reduce(|mut first, second| { first.merge(second); first });
    (combined, suppressed)
}

fn paused_loss_count(span: LossSpan, start: QpcTick, end: QpcTick) -> u64 {
    if span.first >= start && span.last < end { span.count } else { 0 }
}

/// Context metadata uses the callback receipt. Resume itself belongs to the new epoch.
fn retain_after_pause(received: QpcTick, start: QpcTick, end: QpcTick, count: &mut u64) -> bool {
    if received >= end { return true; }
    if received >= start { *count += 1; }
    false
}

fn defer_notice(future: &mut VecDeque<Notice>, notice: Notice) {
    if future.len() == FUTURE_NOTICE_LIMIT { future.pop_front(); }
    future.push_back(notice);
}

/// The `kind` of a window row: the foreground window, or a top-level window event.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum WindowRowKind {
    Foreground,
    WindowTitle,
    /// Rate-limited per window (C4).
    WindowLocation,
    WindowShown,
    WindowHidden,
}

/// The window row kind of a top-level window event.
fn window_event_kind(event: u32) -> Option<WindowRowKind> {
    match event {
        EVENT_OBJECT_NAMECHANGE => Some(WindowRowKind::WindowTitle),
        EVENT_OBJECT_LOCATIONCHANGE => Some(WindowRowKind::WindowLocation),
        EVENT_OBJECT_SHOW => Some(WindowRowKind::WindowShown),
        EVENT_OBJECT_HIDE => Some(WindowRowKind::WindowHidden),
        _ => None,
    }
}

/// A cursor name change asks for an immediate cursor sample.
fn cursor_notified(notices: &[Notice]) -> bool {
    notices.iter().any(|notice| notice.event == EVENT_OBJECT_NAMECHANGE && notice.object == OBJID_CURSOR as i32)
}

/// A `caret` row for `notice` from the focus snapshot read after it.
fn caret_row(visit: Visit, notice: Notice, snapshot: FocusSnapshot, receipt: Receipt) -> Result<Value, ProbeError> {
    let visible = notice.event != EVENT_OBJECT_HIDE && snapshot.caret.is_some();
    let change = match notice.event {
        EVENT_OBJECT_SHOW => "show",
        EVENT_OBJECT_HIDE => "hide",
        _ => "location",
    };
    let mut row = json!({ "kind": "caret", "generation": visit.generation, "change": change,
        "visible": visible, "bounds": visible.then_some(snapshot.caret).flatten() });
    add_win_event_timing(&mut row, notice, receipt)?;
    Ok(row)
}

/// The focus of `foreground` still has an elevated visit's `focus` identity,
/// and no local password marker contradicts the collector's.
pub(super) fn elevated_focus_matches(foreground: WindowProcess, focus: FocusAtReceipt) -> bool {
    FocusSnapshot::read(foreground).is_some_and(|native| native.matches_identity(focus)
        && native.focus.password_style.is_none_or(|local| focus.password_style == Some(local)))
}

/// A typed TextEdit input loss, clipped to the admission; `None` when it
/// ended before the admission (I7).
fn text_loss(receipt: Receipt, reason: LossReason, span: LossSpan) -> Option<LossEvidence> {
    if span.last < receipt.boundary.qpc { return None; }
    let first = receipt.clock.time(span.first.max(receipt.boundary.qpc)).ok()?;
    let last = receipt.clock.time(span.last).ok()?;
    Some(LossEvidence::ordinary(reason, Some(LossProducer::TextEdit), std::num::NonZeroU64::new(span.count)?, first, last))
}

fn read_window(window: WindowId) -> Option<WindowProcess> {
    WindowProcess::read(::windows::Win32::Foundation::HWND(window.0 as usize as *mut _))
}

#[cfg(test)]
pub(super) mod tests {
    use std::num::NonZeroU32;

    use super::*;

    pub(in crate::platform::windows) fn visit(generation: u64, window: u64, pid: u32, started_at: i64) -> Visit {
        let pid = NonZeroU32::new(pid).expect("a nonzero pid");
        Visit {
            generation: FocusGeneration(generation), started_at: QpcTick(started_at),
            foreground: WindowProcess { window: WindowId(window), process: ProcessInstance { pid, creation_filetime: 5 }, thread: NonZeroU32::MIN },
            native: None, uia_blocked: None, elevated: None,
        }
    }

    pub(in crate::platform::windows) fn paused_fixture(receipt: Receipt, start: QpcTick, end: QpcTick, stopping: bool)
        -> (LossEvidence, u64) {
        use screen_fix_native_observation::LossCounter;
        let foreground = LossCounter::default();
        let enrichment = LossCounter::default();
        let mut deferred = Losses::default();
        foreground.note(LossSpan::at(QpcTick(11)));
        foreground.note(LossSpan::at(QpcTick(14)));
        enrichment.note(LossSpan { count: 2, first: QpcTick(24), last: QpcTick(31) });
        deferred.note(LossReason::NotificationOverflow, LossSpan::at(QpcTick(15)));
        let take = |deferred: &mut Losses| [foreground.take(), enrichment.take(), deferred.take_notification_overflow()];
        let (combined, suppressed) = paused_window_losses(take(&mut deferred), start, end, stopping);
        let span = combined.unwrap();
        // Reopening can invalidate a pending observation. It must not place the
        // same loss in the context ledger again on the next poll or at Stop.
        let opening = combined.filter(|loss| !stopping && loss.last >= end);
        assert_eq!(relevant_losses([opening, None, None], end).is_some(), !stopping);
        assert_eq!(paused_window_losses(take(&mut deferred), start, end, stopping), (None, 0));
        deferred.close_pending([foreground.take(), enrichment.take()], end);
        assert!(deferred.take_notification_overflow().is_none());
        let first = receipt.clock.time(span.first).unwrap();
        let last = receipt.clock.time(span.last.min(end)).unwrap();
        (context_gap(LossReason::NotificationOverflow, span, std::num::NonZeroU64::new(span.count).unwrap(),
            first, last), suppressed)
    }

    #[test]
    fn opening_loss_invalidates_only_overlapping_observations() {
        let after = QpcTick(10);
        let old = Some(LossSpan::at(QpcTick(9)));
        let equal = Some(LossSpan::at(after));
        let fresh = Some(LossSpan::at(QpcTick(13)));
        assert_eq!(relevant_losses([old, None, None], after), None);
        assert_eq!(relevant_losses([equal, None, None], after), equal);
        assert_eq!(relevant_losses([old, None, fresh], after), fresh);
        assert_eq!(relevant_losses([fresh, None, old], after), fresh);
        let crossing = Some(LossSpan { count: 2, first: QpcTick(8), last: after });
        assert_eq!(relevant_losses([crossing, None, fresh], after),
            Some(LossSpan { count: 3, first: QpcTick(8), last: QpcTick(13) }));
    }

    #[test]
    fn countdown_eviction_does_not_restore_an_expired_loss() {
        let sample = QpcTick(10);
        let mut losses = Losses::default();
        let crossing = LossSpan { count: 2, first: QpcTick(8), last: sample };
        losses.note(LossReason::ClipboardQueue, crossing);
        losses.note(LossReason::NotificationOverflow, LossSpan::at(QpcTick(9)));
        losses.begin_countdown_drain(sample);
        losses.note(LossReason::NotificationOverflow, LossSpan::at(sample));
        assert_eq!(losses.take_notification_overflow(), Some(LossSpan::at(sample)));
        assert_eq!(losses.clipboard_before_resume(QpcTick(11)), Some(crossing));
        assert!(losses.0.is_empty());
    }

    #[test]
    fn deferred_notice_overflow_keeps_the_newest_without_a_loss_event() {
        let mut future = VecDeque::new();
        let mut losses = Losses::default();
        for index in 0..=FUTURE_NOTICE_LIMIT {
            let notice = Notice { event: EVENT_SYSTEM_FOREGROUND, window: WindowId(1), object: 0, thread: 0,
                timing: None, source_tick: None, receipt: QpcTick(index as i64 + 1) };
            defer_notice(&mut future, notice);
        }
        assert_eq!(future.len(), FUTURE_NOTICE_LIMIT);
        assert_eq!(future.front().unwrap().receipt, QpcTick(2));
        assert_eq!(future.back().unwrap().receipt, QpcTick(FUTURE_NOTICE_LIMIT as i64 + 1));
        assert!(losses.take_notification_overflow().is_none());
    }

    #[test]
    fn stop_collects_pending_notification_loss_once_and_excludes_later_sources() {
        let mut losses = Losses::default();
        losses.note(LossReason::NotificationOverflow, LossSpan::at(QpcTick(8)));
        losses.note(LossReason::ClipboardQueue, LossSpan::at(QpcTick(7)));
        losses.note(LossReason::StagingPressure, LossSpan::at(QpcTick(13)));
        let crossing = LossSpan { first: QpcTick(10), last: QpcTick(12), count: 2 };
        losses.note(LossReason::ClipboardQueue, LossSpan::at(QpcTick(10)));
        losses.close_pending([Some(crossing), Some(LossSpan::at(QpcTick(11)))], QpcTick(10));
        assert_eq!(losses.take_notification_overflow(),
            Some(LossSpan { first: QpcTick(8), last: QpcTick(12), count: 3 }));
        losses.close_pending([None, None], QpcTick(10));
        assert_eq!(losses.take_notification_overflow(), None);
        assert_eq!(losses.0, vec![(LossReason::ClipboardQueue,
            LossSpan { first: QpcTick(7), last: QpcTick(10), count: 2 })]);
    }

    #[test]
    fn clipboard_loss_at_resume_stays_separate_from_paused_loss() {
        let end = QpcTick(20);
        let paused = LossSpan::at(QpcTick(12));
        let resumed = LossSpan::at(end);
        let mut losses = Losses::default();
        losses.note(LossReason::ClipboardQueue, paused);
        assert_eq!(losses.clipboard_before_resume(end), Some(paused));
        losses.note(LossReason::ClipboardQueue, resumed);
        assert_eq!(losses.clipboard_before_resume(end), None);
        assert_eq!(losses.0, vec![(LossReason::ClipboardQueue, resumed)]);
        let mut losses = Losses::default();
        losses.note(LossReason::ClipboardQueue, paused);
        let crossing = LossSpan { first: QpcTick(19), last: QpcTick(21), count: 2 };
        losses.note(LossReason::ClipboardQueue, crossing);
        assert_eq!(losses.clipboard_before_resume(end),
            Some(LossSpan { first: QpcTick(12), last: QpcTick(21), count: 3 }));
        assert!(losses.0.is_empty());
    }

    #[test]
    fn late_window_overflow_preserves_a_closed_interval_after_resume() {
        use crate::protocol::{AdmissionEpoch, QpcFrequency};
        let receipt = Receipt {
            clock: ClockOrigin { origin_qpc: QpcTick(10), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap()) },
            qpc: QpcTick(40), tick_anchor: None,
            boundary: crate::session::AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(30), time: SessionTimeUs(20) },
        };
        let span = LossSpan { first: QpcTick(15), last: QpcTick(25), count: 3 };
        let gap = admitted_gap(LossReason::NotificationOverflow, span, receipt, receipt.qpc).unwrap();
        let crate::package::outcome::LossScope::Ordinary(range) = gap.scope else { panic!("ordinary gap") };
        println!("PERF_PAUSE late source={:?} count={:?} opening={} received={}", range.qpc.map(|ticks| ticks.map(|tick| tick.0)), gap.count.known(), receipt.boundary.qpc.0, receipt.qpc.0);
        assert_eq!(gap.count.known(), Some(3));
        assert_eq!(range.qpc, Some([span.first, span.last]));
        assert_eq!((range.first_t_us, range.last_t_us), (SessionTimeUs(5), SessionTimeUs(15)));
        assert!(admitted_gap(LossReason::ClipboardQueue, span, receipt, receipt.qpc).is_none());
        assert!(admitted_gap(LossReason::NotificationOverflow, LossSpan::at(QpcTick(9)), receipt, receipt.qpc).is_none());
    }

    #[test]
    fn context_gap_keeps_native_bounds_when_admission_clips_the_range() {
        let span = LossSpan { first: QpcTick(9), last: QpcTick(21), count: 5 };
        let gap = context_gap(LossReason::NotificationOverflow, span,
            std::num::NonZeroU64::new(span.count).unwrap(), SessionTimeUs(10), SessionTimeUs(20));
        let crate::package::outcome::LossScope::Ordinary(range) = gap.scope else { panic!("ordinary gap") };
        assert_eq!(gap.count.known(), Some(5));
        assert_eq!(range.qpc, Some([QpcTick(9), QpcTick(21)]));
        assert_eq!((range.first_t_us, range.last_t_us), (SessionTimeUs(10), SessionTimeUs(20)));
    }

    #[test]
    fn only_a_wholly_paused_loss_span_contributes_to_resume() {
        for (first, last, expected) in [(9, 12, 0), (10, 19, 5), (11, 20, 0), (9, 21, 0), (20, 22, 0)] {
            let span = LossSpan { count: 5, first: QpcTick(first), last: QpcTick(last) };
            let actual = paused_loss_count(span, QpcTick(10), QpcTick(20));
            println!("PERF_PAUSE extent first={first} last={last} count={} expected={expected} actual={actual}", span.count);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn staging_evicts_by_arrival_even_when_source_times_are_reversed() {
        for limit in [FUTURE_COMMIT_LIMIT, CURSOR_STAGING_LIMIT] {
            let mut queue = VecDeque::new();
            for stamp in (1..=limit as i64).rev() {
                stage_latest(&mut queue, limit, QpcTick(stamp));
            }
            stage_latest(&mut queue, limit, QpcTick(0));
            assert_eq!(queue.into_iter().collect::<Vec<_>>(), (0..limit as i64).rev().map(QpcTick).collect::<Vec<_>>());
        }
    }

    #[test]
    fn paused_loss_count_is_decided_before_combining_notification_sources() {
        let inside = LossSpan { count: 5, first: QpcTick(10), last: QpcTick(19) };
        let outside = LossSpan::at(QpcTick(20));
        for losses in [[Some(inside), Some(outside), None], [Some(outside), Some(inside), None]] {
            let (combined, suppressed) = paused_window_losses(losses, QpcTick(10), QpcTick(20), false);
            let gap = combined.unwrap();
            println!("PERF_PAUSE merged first={} last={} count={} suppressed={suppressed}", gap.first.0, gap.last.0, gap.count);
            assert_eq!((gap.first, gap.last, gap.count), (QpcTick(10), QpcTick(20), 6));
            assert_eq!(suppressed, 5);
        }
    }

    #[test]
    fn paused_stop_excludes_only_sources_entirely_after_the_stop() {
        let start = QpcTick(10);
        let end = QpcTick(20);
        let inside = LossSpan::at(QpcTick(19));
        let crossing = LossSpan { first: end, last: QpcTick(21), count: 2 };
        let later = LossSpan::at(QpcTick(22));
        let mut sources = [Some(inside), Some(crossing), Some(later)];
        for _ in 0..sources.len() {
            let (gap, suppressed) = paused_window_losses(sources, start, end, true);
            println!("PERF_PAUSE stop gap={:?} suppressed={suppressed}", gap.map(|span| (span.first.0, span.last.0, span.count)));
            assert_eq!(gap, Some(LossSpan { first: QpcTick(19), last: QpcTick(21), count: 3 }));
            assert_eq!(suppressed, 1);
            sources.rotate_left(1);
        }
        assert_eq!(paused_window_losses([Some(later), None, None], start, end, true), (None, 0));
        assert_eq!(paused_window_losses([Some(later), None, None], start, end, false), (Some(later), 0));
    }

    #[test]
    fn paused_window_receipts_cover_only_the_half_open_interval() {
        let mut count = 0;
        let receipts: Vec<_> = [20, 9, 10, 21, 19].into_iter().filter(|tick| {
            let notice = Notice { event: EVENT_SYSTEM_FOREGROUND, window: WindowId(1), object: 0,
                thread: 0, timing: None, source_tick: None, receipt: QpcTick(*tick) };
            retain_after_pause(notice.receipt, QpcTick(10), QpcTick(20), &mut count)
        }).collect();
        assert_eq!(count, 2);
        assert_eq!(receipts, [20, 21]);

        let mut countdown = 0;
        let sample = QpcTick(20);
        let kept: Vec<_> = [19, 20, 21].into_iter().filter(|tick|
            retain_after_pause(QpcTick(*tick), sample, sample, &mut countdown)).collect();
        assert_eq!(kept, [20, 21]);
        assert_eq!(countdown, 0);
    }

    /// The row of an approved window whose metadata cannot be read.
    #[test]
    fn unreadable_window_bytes() -> serde_json::Result<()> {
        let pid = NonZeroU32::MIN.saturating_add(6);
        let proof = WindowProcess { window: WindowId(42), process: ProcessInstance { pid, creation_filetime: 9 }, thread: NonZeroU32::MIN };
        assert_eq!(serde_json::to_string(&unreadable_window_row(WindowRowKind::WindowShown, proof))?,
            r#"{"approved":true,"kind":"window_shown","metadata":"unavailable","pid":7,"window":42}"#);
        Ok(())
    }
}

#[cfg(test)]
#[path = "context/winevent_direct_tests.rs"]
mod winevent_direct_tests;
