use std::{
    sync::Arc,
    thread::{self, JoinHandle},
};

use screen_fix_native_observation::{fifo, events::Notifications, identity::WindowProcess, windows::FocusSnapshot};
use screen_fix_protocol::{QpcTick, ipc::elevated::{NativeObservation, runtime::CoverageReason}};

use crate::win::{Failure, Result};
use super::{
    grant::{BoundFocus, Grant, InputLoss}, outbox::{Positions, Outbox}, lifetime::qpc,
    timing::{NOTICE_HOLDBACK, NOTICE_POLL, NOTICE_STALL}, witness::coarse_lower,
};

pub(super) struct Owner {
    focus: fifo::Sender<BoundFocus>,
    worker: JoinHandle<Result<()>>,
    ready: Option<fifo::Receiver<()>>,
}

impl Owner {
    pub(super) fn start(grant: Arc<Grant>, initial: BoundFocus, send: Outbox, updates: fifo::Sender<WindowProcess>, owner_wake: Arc<fifo::Wake>) -> Result<Self> {
        let (initialized, ready) = fifo::channel_with_capacity(owner_wake, 1);
        let (focus, bindings) = fifo::channel_with_capacity(Default::default(), 1);
        let worker = thread::Builder::new().name("elevated-notices".into()).spawn(move || {
            let notices = Notifications::start_scoped().map_err(|_| Failure::Witness)?;
            initialized.send(());
            let outcome = poll(&grant, &send, &updates, &notices, initial, bindings);
            let joined = notices.join();
            outcome.and(if joined { Ok(()) } else { Err(Failure::Witness) })
        }).map_err(|_| Failure::Supervisor)?;
        Ok(Self { worker, focus, ready: Some(ready) })
    }

    pub(super) fn update_focus(&self, focus: BoundFocus) { self.focus.send(focus); }

    pub(super) fn ended(&self) -> bool { self.worker.is_finished() }

    pub(super) fn ready(&mut self) -> bool {
        if let Some(input) = &mut self.ready {
            if input.try_recv().is_err() { return false; }
            self.ready = None;
        }
        true
    }

    pub(super) fn join(self) -> Result<()> {
        self.worker.join().map_err(|_| Failure::Supervisor)?
    }
}

fn poll(grant: &Arc<Grant>, send: &Outbox, updates: &fifo::Sender<WindowProcess>, notices: &Notifications,
    mut focus: BoundFocus, mut bindings: fifo::Receiver<BoundFocus>,
) -> Result<()> {
    let lifetime = &grant.session().lifetime;
    let target = grant.target();
    // Allow already-dispatched notifications to drain before advancing
    // receipt coverage. The separate witness still revokes on a late source
    // event even if it arrives beyond the materialization holdback.
    let holdback = lifetime.ticks(NOTICE_HOLDBACK)?;
    let stall = lifetime.ticks(NOTICE_STALL)?;
    let mut last = None;
    let mut positions = Positions::default();
    while !grant.stopped() {
        if let Ok(next) = bindings.try_recv() { focus = next; }
        let visit = focus.visit;
        let floor = grant.read_floor(false).ok().zip(grant.witnessed_at(visit, &focus.abort))
            .filter(|_| focus.native.is_some() && focus.abort.check().is_ok());
        let previous = last.filter(|(binding, _)| *binding == visit).map(|(_, before)| before);
        let ready = notices.before_qpc();
        let now = qpc()?;
        for notice in notices.drain() {
            let Some((floor, _)) = floor else { continue };
            if notice.receipt <= floor || grant.read_floor(false).is_err() || focus.abort.check().is_err() { continue; }
            if notice.window.0 != 0 && notice.source_tick.is_some() {
                let native = WindowProcess {
                    window: notice.window, process: target.process.instance(), thread: target.window.thread,
                }.hwnd();
                if let Some(window) = WindowProcess::read(native)
                    && window.thread.get() == notice.thread && grant.read_floor(false).is_ok()
                {
                    updates.send(window);
                }
            }
            let foreground = notice.window == target.window.window && notice.thread == target.window.thread.get();
            let active_focus = notice.object == windows_sys::Win32::UI::WindowsAndMessaging::OBJID_CARET as i32
                && focus.native.is_some_and(|expected| {
                    notice.thread == expected.thread.get() && FocusSnapshot::read(visit.foreground.into()).is_some_and(|native| {
                        native.focus == expected && (notice.window == expected.window || Some(notice.window) == native.caret_window)
                    })
                });
            if !foreground && !active_focus {
                continue;
            }
            let Some(lower) = notice.source_tick.and_then(|tick| coarse_lower(tick.0, lifetime)) else {
                grant.mark_uncertain(&focus);
                continue;
            };
            if lower > notice.receipt {
                grant.mark_uncertain(&focus);
                continue;
            }
            if previous.is_some_and(|before| lower < before) {
                grant.late_notice(&focus, lower.max(grant.armed_qpc()));
                continue;
            }
            if lower <= floor { continue; }
            if !send.notice(&mut positions, grant, &focus, NativeObservation {
                visit, first_qpc: lower, observed_qpc: notice.receipt, value: notice,
            })? {
                grant.input_loss(&focus, InputLoss { before: lower, reason: CoverageReason::UncertifiedSource, gap: None });
            }
        }
        let lost = notices.take_loss().is_some();
        if floor.is_some() && lost { grant.mark_uncertain(&focus); }
        if !notices.running() { return Err(Failure::Witness); }
        if let Some((floor, witness_qpc)) = floor {
            let capped = ready.min(witness_qpc);
            if now.0.saturating_sub(capped.max(floor).0) >= stall {
                return Err(Failure::Witness);
            }
            let before_qpc = QpcTick(capped.0.saturating_sub(holdback));
            if before_qpc > floor.max(previous.unwrap_or(floor))
                && grant.witnessed_at(visit, &focus.abort).is_some_and(|fresh| fresh >= witness_qpc)
                && send.progress(grant, &focus, before_qpc, witness_qpc)?
            {
                last = Some((visit, before_qpc));
            }
        }
        thread::park_timeout(NOTICE_POLL);
    }
    Ok(())
}
