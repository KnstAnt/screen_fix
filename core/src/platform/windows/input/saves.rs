//! Fixture and checkpoint Saves: routing a confirmed fixture Save to the
//! still endpoints, and the elevated Saves deferred until their receipt is
//! certified.

use std::collections::VecDeque;

use crate::{
    capture::save::{
        ConfirmationSource, ConfirmedSave, FixtureSaveError, FixtureSaveResult, MonitorRoutingBasis, SaveEvidence, SaveRouting,
        SaveWindowContext,
    },
    platform::windows::controller::{FixtureNotice, MAX_FIXTURE_SAVES, Receipt},
    protocol::{QpcTick, RecordTime, RequestId, SessionTimeUs, ipc::elevated::VisitBinding},
};

use super::{ContextWriter, ProbeError, PumpEnv, WorkerSession, unavailable};
use super::super::{context::Context, stills};

/// The Saves of an elevated visit, answered once the certified prefix
/// covers their receipts.
#[derive(Default)]
pub(super) struct ElevatedSaves {
    fixtures: VecDeque<FixtureNotice>,
    checkpoints: VecDeque<(RequestId, QpcTick)>,
}

impl ElevatedSaves {
    pub(super) fn fixture(&mut self, notice: FixtureNotice) {
        if self.fixtures.len() < MAX_FIXTURE_SAVES {
            self.fixtures.push_back(notice);
        } else {
            notice.finish(Err(FixtureSaveError::Busy));
        }
    }

    pub(super) fn checkpoint(&mut self, id: RequestId, at: QpcTick) {
        self.checkpoints.push_back((id, at));
    }

    /// Include accepted checkpoints first seen in the closing control batch in the final poll.
    pub(super) fn closing_checkpoints(&mut self, controls: &super::ControlPrefix) {
        for notice in controls.notices() {
            if notice.outcome == super::ControlOutcome::CheckpointRequested {
                self.checkpoint(notice.activation.checkpoint().id, notice.activation.at);
            }
        }
    }

    fn poll_fixtures(
        &mut self, certified: Option<(VisitBinding, QpcTick)>, receipt: Receipt, session: &WorkerSession,
        closing: bool, mut route: impl FnMut(&FixtureNotice, VisitBinding) -> FixtureSaveResult,
    ) {
        for _ in 0..self.fixtures.len() {
            let Some(notice) = self.fixtures.pop_front() else { break; };
            let received = notice.receipt.qpc;
            let result = if receipt.boundary != notice.receipt.boundary || session.stop_requested() {
                Err(FixtureSaveError::AdmissionClosed)
            } else if let Some((binding, _)) = certified.filter(|(_, before)| received < *before) {
                route(&notice, binding)
            } else if closing {
                Err(FixtureSaveError::AdmissionClosed)
            } else {
                self.fixtures.push_back(notice);
                continue;
            };
            notice.finish(result);
        }
    }

    /// Resolve deferred Saves against the certified prefix. When `closing`
    /// (Pause or Stop, E4), this is the final poll: uncertified checkpoints
    /// receive `admission_closed`.
    pub(super) fn poll(
        &mut self, certified: Option<(VisitBinding, QpcTick)>, receipt: Receipt, observed: QpcTick, env: PumpEnv<'_>,
        native: &mut Context<'_>, context: &mut ContextWriter, closing: bool,
    ) -> Result<(), ProbeError> {
        receipt.clock.time(observed)?;
        self.poll_fixtures(certified, receipt, env.session, closing, |notice, binding| {
            route_fixture(notice, env, native, receipt, Some(binding))
        });
        let Some(timing) = ContextWriter::timing(receipt, observed)? else { return Ok(()) };
        let mut row = |id: RequestId, at: QpcTick, selected: Result<SaveWindowContext, CheckpointUnavailable>| {
            let row = checkpoint_context_row(id, receipt.clock.time(at).ok(), selected)
                .map_err(|_| unavailable("Encode a checkpoint context row"))?;
            context.event(row, timing)
        };
        for _ in 0..self.checkpoints.len() {
            let Some((id, at)) = self.checkpoints.pop_front() else { break; };
            let available = certified.filter(|(_, before)| at < *before);
            if available.is_none() && !closing {
                self.checkpoints.push_back((id, at));
                continue;
            }
            let selected = available.and_then(|(binding, _)| native.checkpoint_context(at, Some(binding)))
                .ok_or(CheckpointUnavailable::AdmissionClosed);
            row(id, at, selected)?;
        }
        Ok(())
    }

    /// Without a closing receipt no row can be written; this happens only
    /// when no admitted epoch closed, so no checkpoint can be pending.
    pub(super) fn close(&mut self) {
        for notice in self.fixtures.drain(..) {
            notice.finish(Err(FixtureSaveError::AdmissionClosed));
        }
        self.checkpoints.clear();
    }
}

/// Route a confirmed fixture Save received in the open interval `open` to
/// the still endpoints of its monitors; `source` is the elevated visit it
/// must belong to, none for the standard source.
pub(super) fn route_fixture(
    notice: &FixtureNotice, env: PumpEnv<'_>, native: &mut Context<'_>, open: Receipt, source: Option<VisitBinding>,
) -> FixtureSaveResult {
    let received = notice.receipt;
    if received.boundary != open.boundary {
        return Err(FixtureSaveError::AdmissionClosed);
    }
    let signal = &notice.signal;
    let (proof, visit) = native.fixture_save_proof(&signal.executable, received.qpc)
        .ok_or(FixtureSaveError::UnapprovedContext)?;
    if visit != source { return Err(FixtureSaveError::UnapprovedContext); }
    let routing = if let Some(monitors) = &signal.affected_monitors {
        SaveRouting::Monitors { monitors: monitors.clone(), basis: MonitorRoutingBasis::ApplicationGeometry }
    } else {
        native.checkpoint_context(received.qpc, source).ok_or(FixtureSaveError::InvalidRouting)?.fallback_routing()
    };
    let SaveRouting::Monitors { .. } = &routing else { return Err(FixtureSaveError::InvalidRouting) };
    let time = received.clock.time(received.qpc).map_err(|_| FixtureSaveError::ClockUnavailable)?;
    let evidence = SaveEvidence {
        id: notice.id, time: RecordTime { recv_t_us: time, source_t_us: None, source_uncertainty_us: None, coarse: None },
        kind: signal.kind, source: ConfirmationSource::Fixture, executable: signal.executable.clone(), request: None,
    };
    let confirmation = ConfirmedSave::new(env.layout.id().clone(), env.session.config(), evidence, routing)
        .map_err(|_| FixtureSaveError::InvalidRouting)?;
    let observations = confirmation.observations().ok_or(FixtureSaveError::InvalidRouting)?;
    let targets = observations.len();
    let mut admitted = 0;
    for confirmation in observations {
        let monitor = confirmation.monitor();
        let Some(geometry) = native.save_geometry(monitor, received.qpc) else { continue; };
        let Some(endpoint) = env.still_endpoints.get(&monitor) else { continue; };
        let reservation = env.still_rows.reserve_public(time, None);
        if endpoint.confirmed_save(stills::Save { reservation, confirmation, geometry, admission: open.boundary.epoch, proof, visit }) {
            admitted += 1;
        }
    }
    if admitted == targets {
        Ok(notice.id)
    } else if admitted == 0 {
        Err(FixtureSaveError::MonitorUnavailable)
    } else {
        Err(FixtureSaveError::PartiallyRouted { id: notice.id, admitted })
    }
}

/// Why a checkpoint Save has no selected context.
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckpointUnavailable {
    AdmissionClosed,
}

/// Whether a checkpoint Save's context was observed.
#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ContextStatus {
    Observed,
    Unavailable,
}

/// The context row of a checkpoint Save's selected context, or of why it has none.
#[derive(serde::Serialize)]
#[serde(tag = "kind", rename = "checkpoint_context")]
struct CheckpointContextRow<S> {
    request_id: RequestId,
    control_receipt_t_us: Option<SessionTimeUs>,
    save_context: Option<S>,
    status: ContextStatus,
    reason: Option<CheckpointUnavailable>,
}

fn checkpoint_context_row<S: serde::Serialize>(
    id: RequestId, control_receipt: Option<SessionTimeUs>, selected: Result<S, CheckpointUnavailable>,
) -> serde_json::Result<serde_json::Value> {
    let status = if selected.is_ok() { ContextStatus::Observed } else { ContextStatus::Unavailable };
    let (save_context, reason) = match selected {
        Ok(selected) => (Some(selected), None),
        Err(reason) => (None, Some(reason)),
    };
    serde_json::to_value(CheckpointContextRow { request_id: id, control_receipt_t_us: control_receipt, save_context, status, reason })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn r17_fixture_save_accepts_late_certification_once() {
        use crate::{
            capture::save::{FixtureSave, SaveKind}, config::ExecutableIdentity,
            protocol::{ClockOrigin, QpcFrequency, SaveId}, session::AdmissionBoundary,
        };
        use std::sync::mpsc::TryRecvError;
        let session = WorkerSession::still_fixture(std::env::temp_dir());
        let visit = super::super::rows::tests::visit();
        let receipt = Receipt {
            clock: ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(std::num::NonZeroU64::new(10_000_000).unwrap()) },
            boundary: AdmissionBoundary { epoch: visit.epoch, qpc: QpcTick(0), time: SessionTimeUs(0) },
            qpc: QpcTick(9), tick_anchor: None,
        };
        let late = Receipt { qpc: QpcTick(3_000_009), ..receipt };
        let submit = |id| FixtureNotice::new(FixtureSave {
            kind: SaveKind::Final, executable: ExecutableIdentity::new("fixture.exe").unwrap(), affected_monitors: None,
        }, id, receipt);
        let mut saves = ElevatedSaves::default();
        let (notice, reply) = submit(SaveId(1));
        saves.fixture(notice);
        saves.poll_fixtures(Some((visit, receipt.qpc)), receipt, &session, false, |_, _| panic!("exclusive prefix"));
        assert_eq!(reply.try_recv(), Err(TryRecvError::Empty));
        // At 10 MHz the next poll is 300 ms later. The source has caught up.
        saves.poll_fixtures(Some((visit, late.qpc)), late, &session, false, |notice, binding| {
            assert_eq!(binding, visit);
            assert_eq!(notice.receipt.qpc, receipt.qpc);
            Ok(notice.id)
        });
        assert_eq!(reply.try_recv(), Ok(Ok(SaveId(1))));
        assert_eq!(reply.try_recv(), Err(TryRecvError::Disconnected));

        let (notice, reply) = submit(SaveId(2));
        saves.fixture(notice);
        saves.poll_fixtures(None, late, &session, false, |_, _| panic!("uncertified"));
        assert_eq!(reply.try_recv(), Err(TryRecvError::Empty));
        saves.poll_fixtures(None, late, &session, true, |_, _| panic!("uncertified at close"));
        assert_eq!(reply.try_recv(), Ok(Err(FixtureSaveError::AdmissionClosed)));
        assert!(saves.fixtures.is_empty());
    }

    #[test]
    fn closing_checkpoint_uses_original_id_and_receipt() {
        use crate::session::hotkey::{ControlNotice, ControlOutcome, HotkeyActivation, RecorderAction};
        use crate::protocol::MessageTickMs;
        let activation = HotkeyActivation { action: RecorderAction::Checkpoint, sequence: 7,
            at: QpcTick(21), message_tick: MessageTickMs(3), virtual_key: 0 };
        let mut saves = ElevatedSaves::default();
        for outcome in [ControlOutcome::CheckpointRequested, ControlOutcome::AlreadyStopping] {
            saves.closing_checkpoints(&super::super::ControlPrefix::from(ControlNotice { activation, outcome }));
        }
        assert_eq!(saves.checkpoints.pop_front(), Some((activation.checkpoint().id, activation.at)));
        assert!(saves.checkpoints.is_empty());
    }

    #[test]
    fn r17_elevated_checkpoints_keep_order_beyond_fixture_capacity() {
        let mut saves = ElevatedSaves::default();
        for n in 1..=12 {
            saves.checkpoint(RequestId(n), QpcTick(n as i64));
        }
        for n in 1..=12 {
            assert_eq!(saves.checkpoints.pop_front(), Some((RequestId(n), QpcTick(n as i64))));
        }
        assert!(saves.checkpoints.is_empty());
    }

    #[test]
    fn checkpoint_context_bytes() -> serde_json::Result<()> {
        let row = checkpoint_context_row(RequestId(5), Some(SessionTimeUs(300)), Err::<Value, _>(CheckpointUnavailable::AdmissionClosed))?;
        assert_eq!(serde_json::to_string(&row)?,
            r#"{"control_receipt_t_us":300,"kind":"checkpoint_context","reason":"admission_closed","request_id":5,"save_context":null,"status":"unavailable"}"#);
        let row = checkpoint_context_row(RequestId(6), None, Ok(json!({ "id": 1 })))?;
        assert_eq!(serde_json::to_string(&row)?,
            r#"{"control_receipt_t_us":null,"kind":"checkpoint_context","reason":null,"request_id":6,"save_context":{"id":1},"status":"observed"}"#);
        Ok(())
    }
}
