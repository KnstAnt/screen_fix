//! The final rows that the input and context journal owners write when an
//! attempt closes (§6.1, INP-13).

use crate::protocol::{MonitorId, SessionTimeUs};

use super::{
    diagnostics::Failure,
    journal::{FinalRow, HealthRecord},
    metadata::{InputBlind, InputBlindReason},
    outcome::HealthKind,
};

/// An input activity loss at close: its health row joins the final context
/// rows and its blind interval the final input rows (INP-13).
pub(crate) struct InputLoss {
    pub(crate) failure: Failure,
    /// The detection receipt.
    pub(crate) at: SessionTimeUs,
    /// The earliest missing receipt.
    pub(crate) first_missing: SessionTimeUs,
    /// The end of the blind interval: the input cutoff, else the session time
    /// at close, else the detection receipt.
    pub(crate) end_t_us: SessionTimeUs,
    pub(crate) reason: InputBlindReason,
}

/// The final rows of the input activity losses.
pub(crate) struct FinalRows {
    blinds: Vec<InputBlind>,
    input_health: Vec<HealthRecord>,
}

impl FinalRows {
    pub(crate) fn collect(losses: impl IntoIterator<Item = InputLoss>) -> Self {
        let mut rows = Self { blinds: Vec::new(), input_health: Vec::new() };
        for loss in losses {
            let blind = InputBlind { start_t_us: loss.first_missing.min(loss.end_t_us), end_t_us: loss.end_t_us, reason: loss.reason };
            rows.input_health.push(HealthRecord {
                kind: HealthKind::InputFailure, failure: loss.failure, detected: loss.at,
                first_affected: Some(blind.start_t_us), ongoing: true, monitor: None, count: None,
            });
            rows.blinds.push(blind);
        }
        rows
    }

    /// The blind interval of the input capture evidence: the first one.
    pub(crate) fn first_blind(&self) -> Option<InputBlind> {
        self.blinds.first().copied()
    }

    /// The final input rows, once.
    pub(crate) fn take_input(&mut self) -> Vec<FinalRow> {
        std::mem::take(&mut self.blinds).into_iter().map(FinalRow::Blind).collect()
    }

    /// Terminal attempt and input failures. Runtime video diagnostics go directly to Context.
    pub(crate) fn context(self, attempt_failure: Option<(Failure, SessionTimeUs)>) -> Vec<FinalRow> {
        let mut health = Vec::new();
        if let Some((failure, at)) = attempt_failure {
            health.push(FinalRow::Health(HealthRecord {
                kind: HealthKind::AttemptFailure, failure, detected: at, first_affected: None,
                ongoing: false, monitor: None, count: None,
            }));
        }
        health.extend(self.input_health.into_iter().map(FinalRow::Health));
        health
    }
}

/// One monitor's video can no longer be produced for the rest of the attempt.
pub(crate) fn video_failure_health(failure: Failure, monitor: MonitorId, at: SessionTimeUs) -> HealthRecord {
    HealthRecord {
        kind: HealthKind::VideoFailure, failure, detected: at, first_affected: Some(at), ongoing: true,
        monitor: Some(monitor), count: None,
    }
}
