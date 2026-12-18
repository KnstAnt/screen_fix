//! Native provenance before the recording's session origin exists. The journal
//! stores raw QPC receipts until normalization produces
//! session-time evidence. No window identity or private payload is persisted.
use serde::{Deserialize, Serialize};
use crate::protocol::{ClockOrigin, MessageTickAnchor, MessageTickMs, QpcTick};
use super::{journal::{JournalRecord, JournalReceipt, Recorder}, reconcile::{Observation, ObservationKind},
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
    /// Exact lifecycle boundary for one admission. Receipt may be much later.
    Boundary { admission: u64, at: QpcTick, allowed: bool },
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
#[serde(try_from = "NativeRow")]
pub(crate) struct Raw {
    #[serde(skip)]
    pub(super) legacy_frequency: Option<crate::protocol::QpcFrequency>,
    pub revision: u64,
    pub observer_qpc: QpcTick,
    pub received: QpcTick,
    pub source: Source,
}
/// Previous attempts serialized the staging receipt inside an evidence envelope.
#[derive(Deserialize)]
pub(super) struct NativeRow {
    pub(super) seq: Option<u64>,
    revision: Option<u64>,
    observer_qpc: Option<QpcTick>,
    envelope: Option<Evidence>,
    staging_clock: Option<ClockOrigin>,
    received: QpcTick,
    source: Source,
}

impl TryFrom<NativeRow> for Raw {
    type Error = &'static str;

    fn try_from(row: NativeRow) -> Result<Self, Self::Error> {
        let (revision, observer_qpc, legacy_frequency) = match (row.revision, row.observer_qpc, row.envelope, row.staging_clock) {
            (Some(revision), Some(observer), None, None) => (revision, observer, None),
            (None, None, Some(event), Some(clock)) => {
                let at = clock.time(row.received).map_err(|_| "Invalid staging receipt")?;
                if event.scope != Scope::Attempt || event.eligibility != Eligibility::Unknown
                    || event.settled_by.is_some() || event.received != at || event.bounds != (Bounds { earliest: at, latest: at }) {
                    return Err("Invalid legacy native evidence envelope");
                }
                (event.revision, clock.origin_qpc, Some(clock.qpc_frequency))
            }
            _ => return Err("Incomplete native journal timing"),
        };
        Ok(Self { revision, observer_qpc, legacy_frequency, received: row.received, source: row.source })
    }
}

impl JournalRecord for Raw {
    fn assign_revision(&mut self, revision: u64) { self.revision = revision; }
    fn receipt(&self) -> JournalReceipt { JournalReceipt::Native(self.received) }
    fn valid_for_append(&self) -> bool {
        self.observer_qpc <= self.received
            && match self.source {
                Source::Transition { bounds, .. } => bounds.is_none_or(|(lo, hi)| lo <= hi && hi <= self.received),
                Source::Snapshot { read, admission, permission, generation } => admission != 0
                    && read.before <= read.after && read.after == self.received
                    && permission.is_some() == generation.is_some() && generation != Some(0)
                    && permission.is_none_or(|p| p.earliest <= p.latest
                        && read.clock.time(read.after).ok() == Some(p.latest)),
                Source::Boundary { admission, at, .. } => admission != 0 && at <= self.received,
                Source::Loss { first, count } => count != 0 && first <= self.received,
                Source::Barrier => true,
            }
    }
}

pub(crate) fn unknown_source_bounds(observer: QpcTick, clock: ClockOrigin, received: QpcTick) -> Option<Bounds> {
    Bounds::new(clock.time(observer.min(clock.origin_qpc)).ok()?, clock.time(received).ok()?)
}

impl Raw {
    pub fn normalize(self, clock: ClockOrigin) -> Option<Observation> {
        if !self.valid_for_append() || self.legacy_frequency.is_some_and(|frequency| frequency != clock.qpc_frequency) { return None; }
        let received = clock.time(self.received).ok()?;
        let mut evidence = Evidence { revision: self.revision, scope: Scope::Attempt,
            bounds: unknown_source_bounds(self.observer_qpc, clock, self.received)?,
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
            Source::Boundary { admission, at, allowed } => {
                let at = clock.time(at).ok()?;
                evidence.scope = Scope::Admission(admission);
                evidence.bounds = Bounds { earliest: at, latest: at };
                evidence.eligibility = if allowed { Eligibility::Allowed } else { Eligibility::Unknown };
                (ObservationKind::Boundary, None)
            }
            Source::Loss { first, .. } => {
                evidence.bounds = Bounds::new(clock.time(first).ok()?, received)?;
                (ObservationKind::Prohibition, None)
            }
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
pub(crate) struct Capture {
    pub observer_qpc: QpcTick,
    pub frequency: crate::protocol::QpcFrequency,
    pub recorder: Recorder<Raw>,
}
impl Capture {
    pub fn append(&self, received: QpcTick, source: Source) {
        self.recorder.append(Raw { legacy_frequency: None, revision: 0, observer_qpc: self.observer_qpc, received, source });
    }
}
