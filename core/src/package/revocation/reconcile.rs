//! Reconcile state observations with the sealed accepted transition history.
//! An observation does not itself claim that a foreground transition occurred.
use serde::{Deserialize, Serialize};
use crate::protocol::SessionTimeUs;
use super::timeline::{Bounds, Eligibility, Evidence, Scope};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ObservationKind {
    Foreground,
    Unchanged,
    Prohibition,
    /// Desktop, notice loss, access or lifecycle discontinuity. Never infer
    /// the state before/through a barrier from a later ordinary snapshot.
    Barrier,
    Boundary,
    Snapshot {
        /// A finite, previously accepted ordinary FrameApproval, not a new
        /// historical token certificate. None for unknown/elevated snapshots.
        ordinary_permission: Option<Bounds>,
    },
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Observation {
    pub evidence: Evidence,
    pub observation: ObservationKind,
    pub approval_generation: Option<u64>,
}
impl Observation {
    pub(crate) fn observed_grant(&self) -> Option<Bounds> {
        let ObservationKind::Snapshot { ordinary_permission: Some(grant) } = self.observation else { return None };
        Some(Bounds { earliest: grant.earliest, latest: self.evidence.bounds.latest })
    }
    pub(crate) fn unchanged(&self) -> bool { matches!(self.observation, ObservationKind::Unchanged) }
    pub fn valid_shape(&self) -> bool {
        match self.observation {
            ObservationKind::Unchanged | ObservationKind::Prohibition | ObservationKind::Foreground => self.evidence.scope == Scope::Attempt
                && self.evidence.eligibility == Eligibility::Unknown && self.approval_generation.is_none(),
            ObservationKind::Boundary => matches!(self.evidence.scope, Scope::Admission(epoch) if epoch != 0)
                && self.evidence.bounds.earliest == self.evidence.bounds.latest
                && self.evidence.bounds.latest <= self.evidence.received
                && matches!(self.evidence.eligibility, Eligibility::Allowed | Eligibility::Unknown)
                && self.approval_generation.is_none(),
            ObservationKind::Barrier => self.evidence.eligibility == Eligibility::Unknown && self.approval_generation.is_none(),
            ObservationKind::Snapshot { ordinary_permission } => matches!(self.evidence.scope, Scope::Admission(epoch) if epoch != 0)
                && ((self.evidence.eligibility == Eligibility::Allowed) == ordinary_permission.is_some())
                && (ordinary_permission.is_some() == self.approval_generation.is_some())
                && self.approval_generation != Some(0)
                && ordinary_permission.is_none_or(|permission| permission.earliest <= permission.latest
                    && permission.earliest <= self.evidence.bounds.latest && self.evidence.bounds.latest <= permission.latest),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Invalid {
    Order,
    Scope,
    Bounds,
    Revision,
    Permission,
    InconsistentSnapshots,
}
#[derive(Debug)]
pub(crate) enum Error<E> { Invalid(Invalid), Output(E) }

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Group { start: SessionTimeUs, end: SessionTimeUs, count: u64, blocked: bool }
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Claim { snapshot: Evidence, start: SessionTimeUs, whole_transition: bool }
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pending { evidence: Evidence, group: Group, confirmed_by: Option<Claim>, resolved: bool }

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Inference {
    pub group_start: SessionTimeUs, pub support_end: SessionTimeUs, pub effect_start: SessionTimeUs,
    pub original_revision: u64, pub settling_revision: u64,
}
fn accept<E>(waiting: &mut Pending, emit: &mut impl FnMut(Evidence) -> Result<(), E>,
    dependencies: &mut impl FnMut(Inference) -> Result<(), E>) -> Result<(), Error<E>> {
    let Some(claim) = waiting.confirmed_by.take() else { return Ok(()); };
    dependencies(Inference { group_start: waiting.group.start, support_end: claim.snapshot.bounds.latest,
        effect_start: if claim.whole_transition { waiting.evidence.bounds.earliest } else { claim.start },
        original_revision: waiting.evidence.revision, settling_revision: claim.snapshot.revision }).map_err(Error::Output)?;
    if claim.whole_transition {
        waiting.evidence.eligibility = Eligibility::Allowed;
    } else {
        // All transitions in this group ended by start. The later checked
        // observation constrains its tail, without choosing the group's last
        // transition or rewriting its unknown intermediate states.
        let mut derived = claim.snapshot;
        derived.bounds = Bounds { earliest: claim.start, latest: claim.start };
        derived.settled_by = Some(claim.snapshot.revision);
        emit(derived).map_err(Error::Output)?;
    }
    waiting.resolved = true;
    Ok(())
}

/// Input is the complete sealed set applicable to ONE admission, sorted by
/// (earliest, latest, revision). Output may add a derived group-tail constraint,
/// explicitly linked to its original snapshot revision, and may be reordered
/// by the bounded pending transition; externally sort it again before the final
/// timeline reducer. All output remains provisional
/// until this entire pass succeeds. No original evidence file is overwritten.
///
/// An isolated unknown foreground transition can be refined; an overlapping
/// group's individual states stay unknown, but its completed tail may receive
/// a separate settled-state constraint. Uncertainty is never resolved by
/// delivery order. The observation's whole read bracket must follow the group,
/// precede every later possible transition and fit the finite ordinary grant.
/// The original reconciliation state, resumable only before EOF acceptance.
/// A checkpoint owns the pending claim and its original evidence, including a
/// transition whose source key precedes the checkpoint's consumed input key.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct State {
    previous: Option<(SessionTimeUs, SessionTimeUs, u64)>,
    barrier_end: Option<SessionTimeUs>,
    group: Option<Group>,
    transition_upper: Option<SessionTimeUs>,
    prohibition_through: Option<SessionTimeUs>,
    pending: Option<Pending>,
    last_known_snapshot: Option<Evidence>,
}
impl State {
    pub(super) fn push<E>(&mut self, admission: u64, seal: u64, item: Observation,
        emit: &mut impl FnMut(Evidence) -> Result<(), E>) -> Result<(), Error<E>> {
        self.push_with_dependencies(admission, seal, item, emit, &mut |_| Ok(()))
    }
    pub(super) fn push_with_dependencies<E>(&mut self, admission: u64, seal: u64, item: Observation,
        emit: &mut impl FnMut(Evidence) -> Result<(), E>, dependencies: &mut impl FnMut(Inference) -> Result<(), E>) -> Result<(), Error<E>> {
        let Self { previous, barrier_end, group, transition_upper, prohibition_through, pending, last_known_snapshot } = self;
        let evidence = item.evidence;
        let key = (evidence.bounds.earliest, evidence.bounds.latest, evidence.revision);
        if previous.is_some_and(|prior| prior > key) { return Err(Error::Invalid(Invalid::Order)); }
        *previous = Some(key);
        if !evidence.scope.valid() || !evidence.scope.applies(admission) { return Err(Error::Invalid(Invalid::Scope)); }
        if evidence.bounds.earliest > evidence.bounds.latest { return Err(Error::Invalid(Invalid::Bounds)); }
        if evidence.revision == 0 || evidence.revision > seal || evidence.settled_by.is_some() {
            return Err(Error::Invalid(Invalid::Revision));
        }
        if !item.valid_shape() { return Err(Error::Invalid(Invalid::Permission)); }
        if let Some(waiting) = pending.as_mut() && waiting.confirmed_by.as_ref().is_some_and(|claim|
            evidence.bounds.earliest > claim.snapshot.bounds.latest) {
            // The input watermark now excludes an unseen transition inside
            // this observation bracket. It is still not a Windows delivery
            // guarantee; the caller supplied the already sealed accepted set.
            accept(waiting, emit, dependencies)?;
        }
        match item.observation {
            ObservationKind::Unchanged => {},
            ObservationKind::Foreground => {
                *transition_upper = Some(transition_upper.map_or(evidence.bounds.latest, |end| end.max(evidence.bounds.latest)));
                if let Some(waiting) = pending.take() { emit(waiting.evidence).map_err(Error::Output)?; }
                let next_group = match *group {
                    Some(mut prior_group) if evidence.bounds.earliest <= prior_group.end => {
                        prior_group.end = prior_group.end.max(evidence.bounds.latest);
                        prior_group.count = prior_group.count.checked_add(1).ok_or(Error::Invalid(Invalid::Bounds))?;
                        prior_group
                    }
                    _ => Group { start: evidence.bounds.earliest, end: evidence.bounds.latest, count: 1,
                        blocked: barrier_end.is_some_and(|end| end >= evidence.bounds.earliest) },
                };
                *group = Some(next_group);
                *pending = Some(Pending { evidence, group: next_group, confirmed_by: None, resolved: false });
                *last_known_snapshot = None;
            }
            ObservationKind::Prohibition | ObservationKind::Barrier | ObservationKind::Boundary => {
                // Exact boundaries break inference across a handoff. A stale
                // ordinary read cannot release a later admission restriction.
                if matches!(item.observation, ObservationKind::Prohibition | ObservationKind::Boundary)
                    && evidence.eligibility == Eligibility::Unknown {
                    *prohibition_through = Some(prohibition_through.map_or(evidence.bounds.latest, |end| end.max(evidence.bounds.latest)));
                }
                if let Some(waiting) = pending.take() { emit(waiting.evidence).map_err(Error::Output)?; }
                *barrier_end = Some(barrier_end.map_or(evidence.bounds.latest, |end| end.max(evidence.bounds.latest)));
                *transition_upper = Some(transition_upper.map_or(evidence.bounds.latest, |end| end.max(evidence.bounds.latest)));
                *group = None;
                *last_known_snapshot = None;
                emit(evidence).map_err(Error::Output)?;
            }
            ObservationKind::Snapshot { ordinary_permission } => {
                if evidence.scope != Scope::Admission(admission) { return Err(Error::Invalid(Invalid::Scope)); }
                if ordinary_permission.is_some_and(|permission| permission.earliest > permission.latest
                    || permission.earliest > evidence.bounds.latest || permission.latest < evidence.bounds.latest)
                    || (evidence.eligibility == Eligibility::Allowed) != ordinary_permission.is_some() {
                    return Err(Error::Invalid(Invalid::Permission));
                }
                if let (Some(until), Some(grant)) = (*prohibition_through, ordinary_permission) {
                    // A snapshot of the old grant cannot reopen a delivered ban,
                    // even if the snapshot's receipt falls inside the banned run.
                    if grant.earliest <= until { return Ok(()); }
                    *prohibition_through = None;
                }
                if last_known_snapshot.is_some_and(|previous| evidence.eligibility != Eligibility::Unknown
                    && previous.eligibility != evidence.eligibility
                    && transition_upper.is_none_or(|end| end < previous.bounds.earliest)) {
                    // Do not fabricate a physical transition at the read time.
                    // The accepted set cannot explain these two known states;
                    // the caller must keep the staged result unpublishable.
                    return Err(Error::Invalid(Invalid::InconsistentSnapshots));
                }
                if evidence.eligibility != Eligibility::Unknown { *last_known_snapshot = Some(evidence); }
                if let Some(waiting) = pending.as_mut() {
                    if waiting.group.count == 1 && waiting.group.end < evidence.bounds.earliest
                        && waiting.evidence.eligibility != Eligibility::Unknown && evidence.eligibility != Eligibility::Unknown
                        && waiting.evidence.eligibility != evidence.eligibility {
                        return Err(Error::Invalid(Invalid::InconsistentSnapshots));
                    }
                    // A conflicting checked observation blocks a pending
                    // inference, including one whose uncertainty overlaps it.
                    if evidence.eligibility != Eligibility::Allowed {
                        waiting.confirmed_by = None;
                        waiting.group.blocked = true;
                    } else if !waiting.resolved && !waiting.group.blocked && waiting.evidence.eligibility == Eligibility::Unknown
                        && waiting.group.end < evidence.bounds.earliest
                        && ordinary_permission.is_some_and(|permission| permission.earliest <= evidence.bounds.earliest
                            && evidence.bounds.latest <= permission.latest) {
                        // Keep the earliest qualifying bracket: waiting for a
                        // later one must not widen the inference's dependency.
                        let permission = ordinary_permission.unwrap();
                        let whole_transition = waiting.group.count == 1 && permission.earliest <= waiting.group.start;
                        waiting.confirmed_by.get_or_insert(Claim { snapshot: evidence,
                            start: waiting.group.end.max(permission.earliest), whole_transition });
                    }
                }
                emit(evidence).map_err(Error::Output)?;
            }
        }
        Ok(())
    }
    /// Consume a CLONE at provisional EOF. Never persist this accepted state as
    /// an append checkpoint: a later source insertion can invalidate its claim.
    pub(super) fn finish<E>(self, emit: impl FnMut(Evidence) -> Result<(), E>) -> Result<(), Error<E>> {
        self.finish_with_dependencies(emit, |_| Ok(()))
    }
    pub(super) fn finish_with_dependencies<E>(self, mut emit: impl FnMut(Evidence) -> Result<(), E>,
        mut dependencies: impl FnMut(Inference) -> Result<(), E>) -> Result<(), Error<E>> {
        if let Some(mut waiting) = self.pending {
            accept(&mut waiting, &mut emit, &mut dependencies)?;
            emit(waiting.evidence).map_err(Error::Output)?;
        }
        Ok(())
    }
}

pub(crate) fn resolve<E>(admission: u64, seal: u64, input: impl IntoIterator<Item = Observation>,
    mut emit: impl FnMut(Evidence) -> Result<(), E>) -> Result<(), Error<E>> {
    let mut state = State::default();
    for item in input { state.push(admission, seal, item, &mut emit)?; }
    state.finish(emit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::timeline::{self, Span};
    fn time(value: i64) -> SessionTimeUs { SessionTimeUs(value) }
    fn bounds(lo: i64, hi: i64) -> Bounds { Bounds::new(time(lo), time(hi)).unwrap() }
    fn event(revision: u64, lo: i64, hi: i64) -> Observation {
        Observation { evidence: Evidence { revision, scope: Scope::Attempt, bounds: bounds(lo, hi),
            received: time(100), eligibility: Eligibility::Unknown, settled_by: None }, observation: ObservationKind::Foreground,
            approval_generation: None }
    }
    fn snapshot(revision: u64, lo: i64, hi: i64, since: i64) -> Observation {
        let mut item = event(revision, lo, hi);
        item.evidence.scope = Scope::Admission(1);
        item.evidence.eligibility = Eligibility::Allowed;
        item.approval_generation = Some(1);
        item.observation = ObservationKind::Snapshot { ordinary_permission: Some(bounds(since, hi)) };
        item
    }
    fn resolved(mut input: Vec<Observation>) -> Vec<Evidence> {
        input.sort_by_key(|r| (r.evidence.bounds.earliest, r.evidence.bounds.latest, r.evidence.revision));
        let mut output = Vec::new();
        resolve(1, 99, input, |e| { output.push(e); Ok::<_, ()>(()) }).unwrap();
        output.sort_by_key(|e| (e.bounds.earliest, e.bounds.latest, e.settled_by.is_some(), e.revision)); output
    }
    fn runs(input: Vec<Observation>) -> Vec<(i64, i64)> {
        let starts = resolved(input);
        let mut ends = starts.clone(); ends.sort_by_key(|e| (e.bounds.latest, e.bounds.earliest, e.settled_by.is_some(), e.revision));
        let mut output = Vec::new();
        timeline::allowed_runs(1, Span::new(time(0), time(100)).unwrap(), 99, starts, ends.clone(), ends,
            |span| { output.push((span.start.0, span.end.0)); Ok::<_, ()>(()) }).unwrap();
        output
    }
    #[test]
    fn recorded_prohibition_distinguishes_two_changes_between_snapshots() {
        let changes = |first| {
            let mut first_change = event(2, 10, 10);
            first_change.observation = first;
            let mut second_change = event(3, 15, 15);
            second_change.observation = ObservationKind::Prohibition;
            runs(vec![snapshot(1, 0, 0, 0), first_change, second_change, snapshot(4, 20, 20, 20)])
        };
        assert_eq!(changes(ObservationKind::Unchanged), vec![(0, 15), (20, 100)]);
        assert_eq!(changes(ObservationKind::Prohibition), vec![(0, 10), (20, 100)]);
    }

    #[test]
    fn old_grant_snapshot_does_not_release_a_recorded_prohibition() {
        let mut late = event(4, 10, 10);
        late.observation = ObservationKind::Prohibition;
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), snapshot(2, 15, 15, 0),
            snapshot(3, 25, 25, 25), late]), vec![(0, 10), (25, 100)]);
    }

    #[test]
    fn late_a_b_a_retains_the_return_tail_without_authorizing_the_middle() {
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), snapshot(2, 50, 50, 0), event(3, 20, 20), event(4, 40, 40)]),
            vec![(0, 20), (40, 100)]);
    }
    #[test]
    fn same_process_transition_can_preserve_continuity() {
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), event(3, 20, 20), snapshot(2, 30, 30, 0)]), vec![(0, 100)]);
    }
    #[test]
    fn snapshot_cannot_extend_a_new_permission_backwards() {
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), event(3, 20, 20), event(4, 40, 40), snapshot(2, 50, 50, 50)]),
            vec![(0, 20), (50, 100)]);
    }
    #[test]
    fn later_transition_limits_the_backward_constraint() {
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), event(3, 20, 20), event(4, 40, 40),
            event(5, 45, 45), snapshot(2, 50, 50, 0)]), vec![(0, 20), (45, 100)]);
    }
    #[test]
    fn loss_or_desktop_barrier_is_not_reclassified_as_allowed() {
        let mut barrier = event(3, 20, 20); barrier.observation = ObservationKind::Barrier;
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), barrier, snapshot(2, 50, 50, 0)]), vec![(0, 20), (50, 100)]);
    }
    #[test]
    fn possible_transition_inside_read_bracket_invalidates_the_backward_claim() {
        let result = resolved(vec![snapshot(1, 0, 0, 0), event(3, 20, 20), snapshot(2, 30, 50, 0), event(4, 40, 60)]);
        assert_eq!(result.iter().find(|e| e.revision == 3).unwrap().eligibility, Eligibility::Unknown);
    }
    #[test]
    fn unresolved_order_does_not_use_delivery_revision_as_a_tie_breaker() {
        let result = resolved(vec![snapshot(1, 0, 0, 0), event(4, 20, 40), event(3, 30, 50), snapshot(2, 60, 60, 0)]);
        for revision in [3, 4] {
            assert_eq!(result.iter().find(|e| e.revision == revision).unwrap().eligibility, Eligibility::Unknown);
        }
        assert_eq!(runs(vec![snapshot(1, 0, 0, 0), event(4, 20, 40), event(3, 30, 50), snapshot(2, 60, 60, 0)]),
            vec![(0, 20), (50, 100)]);
        let derived = result.iter().find(|e| e.settled_by == Some(2)).unwrap();
        assert_eq!(derived.bounds, bounds(50, 50));
    }
    #[test]
    fn conflicting_known_snapshots_without_transition_are_not_a_successful_timeline() {
        let mut forbidden = snapshot(4, 40, 40, 0);
        forbidden.evidence.eligibility = Eligibility::Forbidden;
        forbidden.approval_generation = None;
        forbidden.observation = ObservationKind::Snapshot { ordinary_permission: None };
        let result = resolve(1, 4, [event(1, 20, 20), snapshot(2, 30, 30, 0), forbidden], |_| Ok::<_, ()>(()));
        assert!(matches!(result, Err(Error::Invalid(Invalid::InconsistentSnapshots))));
    }
    #[test]
    fn unknown_snapshot_does_not_hide_a_contradiction_or_erase_a_real_transition() {
        let mut unknown = snapshot(2, 20, 20, 0);
        unknown.evidence.eligibility = Eligibility::Unknown;
        unknown.approval_generation = None;
        unknown.observation = ObservationKind::Snapshot { ordinary_permission: None };
        let mut forbidden = snapshot(3, 30, 30, 0);
        forbidden.evidence.eligibility = Eligibility::Forbidden;
        forbidden.approval_generation = None;
        forbidden.observation = ObservationKind::Snapshot { ordinary_permission: None };
        let result = resolve(1, 4, [snapshot(1, 10, 10, 0), unknown, forbidden], |_| Ok::<_, ()>(()));
        assert!(matches!(result, Err(Error::Invalid(Invalid::InconsistentSnapshots))));
        let result = resolve(1, 4, [snapshot(1, 10, 10, 0), event(4, 15, 15), unknown, forbidden], |_| Ok::<_, ()>(()));
        assert!(result.is_ok());
    }
    #[test]
    fn transition_uncertainty_can_explain_a_change_between_later_snapshots() {
        let mut forbidden = snapshot(3, 30, 30, 0);
        forbidden.evidence.eligibility = Eligibility::Forbidden;
        forbidden.approval_generation = None;
        forbidden.observation = ObservationKind::Snapshot { ordinary_permission: None };
        let result = resolve(1, 3, [event(1, 15, 40), snapshot(2, 20, 20, 0), forbidden], |_| Ok::<_, ()>(()));
        assert!(result.is_ok());
    }
}
