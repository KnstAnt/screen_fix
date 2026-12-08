//! Native provenance before the recording's session origin exists. The journal
//! envelope uses its own explicit staging origin; only normalization produces
//! session-time evidence. No window identity or private payload is persisted.
use serde::{Deserialize, Serialize};
use crate::protocol::{ClockOrigin, MessageTickAnchor, MessageTickMs, QpcTick};
use super::{journal::{Record, Recorder}, reconcile::{Observation, ObservationKind},
    timeline::{Bounds, Eligibility, Evidence, Scope}};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Read {
    pub clock: ClockOrigin,
    pub before: QpcTick,
    pub after: QpcTick,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Source {
    Transition {
        foreground: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prohibited: Option<bool>,
        source_tick: Option<MessageTickMs>,
        anchor: Option<MessageTickAnchor>,
        bounds: Option<(QpcTick, QpcTick)>,
    },
    Snapshot {
        read: Read,
        admission: u64,
        permission: Option<Bounds>,
        generation: Option<u64>,
    },
    /// Receipt bounds describe the loss report, not the missing transition's
    /// source time. Normalization therefore starts uncertainty at attempt start.
    Loss { first: QpcTick, count: u64 },
    Barrier,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Raw {
    pub envelope: Evidence,
    pub staging_clock: ClockOrigin,
    pub received: QpcTick,
    pub source: Source,
}
impl Record for Raw {
    fn evidence(&self) -> &Evidence { &self.envelope }
    fn evidence_mut(&mut self) -> &mut Evidence { &mut self.envelope }
    fn valid_original(&self) -> bool {
        self.envelope.scope == Scope::Attempt && self.envelope.eligibility == Eligibility::Unknown
            && self.staging_clock.time(self.received).ok().is_some_and(|at|
                self.envelope.received == at && self.envelope.bounds == Bounds { earliest: at, latest: at })
            && match self.source {
                Source::Transition { bounds, .. } => bounds.is_none_or(|(lo, hi)| lo <= hi && hi <= self.received),
                Source::Snapshot { read, admission, permission, generation } => admission != 0
                    && read.before <= read.after && read.after == self.received
                    && read.clock.qpc_frequency == self.staging_clock.qpc_frequency
                    && permission.is_some() == generation.is_some() && generation != Some(0)
                    && permission.is_none_or(|p| p.earliest <= p.latest
                        && read.clock.time(read.after).ok() == Some(p.latest)),
                Source::Loss { first, count } => count != 0 && first <= self.received,
                Source::Barrier => true,
            }
    }
}

pub(crate) fn unknown_source_bounds(staging: ClockOrigin, clock: ClockOrigin, received: QpcTick) -> Option<Bounds> {
    Bounds::new(clock.time(staging.origin_qpc.min(clock.origin_qpc)).ok()?, clock.time(received).ok()?)
}

impl Raw {
    pub fn normalize(self, clock: ClockOrigin) -> Option<Observation> {
        if !self.valid_original() || clock.qpc_frequency != self.staging_clock.qpc_frequency { return None; }
        let received = clock.time(self.received).ok()?;
        let mut evidence = Evidence { revision: self.envelope.revision, scope: Scope::Attempt,
            bounds: unknown_source_bounds(self.staging_clock, clock, self.received)?,
            received, eligibility: Eligibility::Unknown, settled_by: None };
        let (observation, approval_generation) = match self.source {
            Source::Transition { foreground, prohibited, bounds, .. } => {
                if let Some((lo, hi)) = bounds {
                    evidence.bounds = Bounds::new(clock.time(lo).ok()?, clock.time(hi).ok()?)?;
                }
                // Missing source timing cannot prove either a window transition
                // or its chronology; do not infer allowed continuity across it.
                let kind = match prohibited {
                    Some(false) => ObservationKind::Unchanged,
                    Some(true) => ObservationKind::Prohibition,
                    None if foreground && bounds.is_some() => ObservationKind::Foreground,
                    None => ObservationKind::Barrier,
                };
                (kind, None)
            }
            Source::Snapshot { read, admission, permission, generation } => {
                if read.clock != clock { return None; }
                evidence.scope = Scope::Admission(admission);
                evidence.bounds = Bounds::new(clock.time(read.before).ok()?, clock.time(read.after).ok()?)?;
                evidence.eligibility = if permission.is_some() { Eligibility::Allowed } else { Eligibility::Unknown };
                (ObservationKind::Snapshot { ordinary_permission: permission }, generation)
            }
            Source::Loss { .. } => (ObservationKind::Prohibition, None),
            Source::Barrier => {
                evidence.bounds = Bounds { earliest: received, latest: received };
                (ObservationKind::Barrier, None)
            }
        };
        let result = Observation { evidence, observation, approval_generation };
        result.valid_shape().then_some(result)
    }
}

#[derive(Clone)]
pub(crate) struct Capture { pub clock: ClockOrigin, pub recorder: Recorder<Raw> }
impl Capture {
    pub fn append(&self, received: QpcTick, source: Source) {
        let Some(at) = self.clock.time(received).ok() else { self.recorder.invalidate(); return; };
        self.recorder.append(Raw { envelope: Evidence { revision: 0, scope: Scope::Attempt,
            bounds: Bounds { earliest: at, latest: at }, received: at, eligibility: Eligibility::Unknown, settled_by: None },
            staging_clock: self.clock, received, source });
    }
}
