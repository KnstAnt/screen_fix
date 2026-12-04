//! Final temporal decisions over a sealed, source-time ordered evidence stream.
//! No pixels or attempt-sized history are retained by this reducer.

use crate::protocol::SessionTimeUs;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Span {
    pub start: SessionTimeUs,
    pub end: SessionTimeUs,
}
impl Span {
    pub fn new(start: SessionTimeUs, end: SessionTimeUs) -> Option<Self> {
        (start < end).then_some(Self { start, end })
    }
    pub fn intersect(self, other: Self) -> Option<Self> {
        Self::new(self.start.max(other.start), self.end.min(other.end))
    }
    /// A capture timestamp is a point, unlike its half-open display interval.
    #[cfg(test)]
    pub fn contains_point(self, at: SessionTimeUs) -> bool { self.start <= at && at < self.end }
}

/// Inclusive uncertainty bounds on the occurrence of one transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Bounds {
    pub earliest: SessionTimeUs,
    pub latest: SessionTimeUs,
}
impl Bounds {
    pub fn new(earliest: SessionTimeUs, latest: SessionTimeUs) -> Option<Self> {
        (earliest <= latest).then_some(Self { earliest, latest })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Eligibility { Allowed, Forbidden, Unknown }

/// Foreground evidence is attempt-wide; lifecycle observations apply only to
/// their admission. A late callback is not reassigned to the current epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "epoch", rename_all = "snake_case")]
pub(crate) enum Scope { Attempt, Admission(u64) }
impl Scope {
    pub fn applies(self, admission: u64) -> bool {
        matches!(self, Self::Attempt) || self == Self::Admission(admission)
    }
    pub fn valid(self) -> bool { !matches!(self, Self::Admission(0)) }
}

/// Classification is supplied by the existing identity/access checks. The
/// temporal reducer cannot upgrade Unknown using a cached executable identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Evidence {
    pub revision: u64,
    pub scope: Scope,
    pub bounds: Bounds,
    pub received: SessionTimeUs,
    pub eligibility: Eligibility,
    /// Only a sealed-history derivation may assert state after every physical
    /// transition at this boundary. The original observation remains separate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_by: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Invalid {
    EmptyEpoch,
    InvalidBounds,
    WrongAdmission,
    UnsealedRevision,
    UnorderedEvidence,
    CandidateCount,
}

/// Three bounded cursors over the same sealed evidence: source lower bounds,
/// source upper bounds, and a second upper-bound cursor for retiring candidates.
/// Sorting/merge is disk-backed; the reducer retains only three records/counts.
struct Cursor<I: Iterator<Item = Evidence>> {
    input: I,
    next: Option<Evidence>,
    previous: Option<(SessionTimeUs, SessionTimeUs, bool, u64)>,
    by_end: bool,
}
impl<I: Iterator<Item = Evidence>> Cursor<I> {
    fn new(input: I, by_end: bool) -> Self {
        let mut result = Self { input, next: None, previous: None, by_end };
        result.next = result.input.next(); result
    }
    fn take(&mut self, admission: u64, seal: u64) -> Result<Option<Evidence>, Invalid> {
        let Some(event) = self.next.take() else { return Ok(None); };
        if !event.scope.valid() || !event.scope.applies(admission) { return Err(Invalid::WrongAdmission); }
        if event.revision == 0 || event.revision > seal { return Err(Invalid::UnsealedRevision); }
        if event.bounds.earliest > event.bounds.latest { return Err(Invalid::InvalidBounds); }
        if event.settled_by.is_some_and(|revision| revision == 0 || revision > seal)
            || (event.settled_by.is_some() && event.bounds.earliest != event.bounds.latest) {
            return Err(Invalid::UnsealedRevision);
        }
        let key = if self.by_end { (event.bounds.latest, event.bounds.earliest, event.settled_by.is_some(), event.revision) }
            else { (event.bounds.earliest, event.bounds.latest, event.settled_by.is_some(), event.revision) };
        if self.previous.is_some_and(|previous| previous > key) { return Err(Invalid::UnorderedEvidence); }
        self.previous = Some(key);
        self.next = self.input.next();
        Ok(Some(event))
    }
}

/// Emit the provably allowed half-open runs of one epoch after accepted-event
/// sealing. Each input is a view of the SAME sealed records; the two end-ordered
/// inputs are independent readers of one file. No callback-order guess is used.
///
/// At time t, retain every potentially latest transition: earliest <= t, unless
/// some definitely completed transition has earliest > its latest. Counts of
/// those candidates decide whether every possible terminal state is Allowed.
/// A point snapshot uses equal lower/upper bounds and can resolve older ambiguity.
pub(crate) fn allowed_runs<E>(admission: u64, epoch: Span, sealed_revision: u64,
    by_start: impl IntoIterator<Item = Evidence>, by_end: impl IntoIterator<Item = Evidence>,
    retire_by_end: impl IntoIterator<Item = Evidence>, mut emit: impl FnMut(Span) -> Result<(), E>,
) -> Result<(), ReduceError<E>> {
    if epoch.start >= epoch.end { return Err(ReduceError::Invalid(Invalid::EmptyEpoch)); }
    let mut starts = Cursor::new(by_start.into_iter(), false);
    let mut ends = Cursor::new(by_end.into_iter(), true);
    let mut retired = Cursor::new(retire_by_end.into_iter(), true);
    let mut counts = [0_u64; 3];
    let mut definite_lower: Option<SessionTimeUs> = None;
    let mut admission_observed = false;
    let mut settled_lower: Option<SessionTimeUs> = None;
    let mut cursor = epoch.start;
    let mut pending: Option<Span> = None;
    let index = |state| match state { Eligibility::Allowed => 0, Eligibility::Forbidden => 1, Eligibility::Unknown => 2 };
    let mut offer = |span: Span| -> Result<(), E> {
        if let Some(previous) = &mut pending && previous.end == span.start { previous.end = span.end; }
        else {
            if let Some(previous) = pending.take() { emit(previous)?; }
            pending = Some(span);
        }
        Ok(())
    };
    loop {
        let next = match (starts.next, ends.next) {
            (Some(start), Some(end)) => Some(start.bounds.earliest.min(end.bounds.latest)),
            (Some(start), None) => Some(start.bounds.earliest),
            (None, Some(end)) => Some(end.bounds.latest),
            (None, None) => None,
        };
        let through = next.unwrap_or(epoch.end).max(epoch.start).min(epoch.end);
        if admission_observed && definite_lower.is_some() && counts[0] != 0 && counts[1] == 0 && counts[2] == 0 {
            if let Some(span) = Span::new(cursor, through) { offer(span).map_err(ReduceError::Output)?; }
        }
        cursor = cursor.max(through);
        let Some(next) = next else { break; };
        while starts.next.is_some_and(|e| e.bounds.earliest == next) {
            let event = starts.take(admission, sealed_revision).map_err(ReduceError::Invalid)?.unwrap();
            let count = &mut counts[index(event.eligibility)];
            *count = count.checked_add(1).ok_or(ReduceError::Invalid(Invalid::CandidateCount))?;
        }
        while ends.next.is_some_and(|e| e.bounds.latest == next) {
            let event = ends.take(admission, sealed_revision).map_err(ReduceError::Invalid)?.unwrap();
            // A foreground event from the previous epoch cannot open a new
            // admission. Its own checked initial observation must complete.
            admission_observed |= event.scope == Scope::Admission(admission) && event.bounds.latest >= epoch.start
                && event.settled_by.is_none();
            if event.settled_by.is_some() {
                settled_lower = Some(settled_lower.map_or(event.bounds.latest, |prior| prior.max(event.bounds.latest)));
            }
            definite_lower = Some(definite_lower.map_or(event.bounds.earliest, |prior| prior.max(event.bounds.earliest)));
        }
        while retired.next.is_some_and(|e| definite_lower.is_some_and(|bound| e.bounds.latest < bound)
            || settled_lower.is_some_and(|bound| e.bounds.latest <= bound
                && !(e.settled_by.is_some() && e.bounds.latest == bound))) {
            let event = retired.take(admission, sealed_revision).map_err(ReduceError::Invalid)?.unwrap();
            let count = &mut counts[index(event.eligibility)];
            *count = count.checked_sub(1).ok_or(ReduceError::Invalid(Invalid::CandidateCount))?;
        }
    }
    // Validate the remaining retire cursor too, including a final possible state.
    while retired.take(admission, sealed_revision).map_err(ReduceError::Invalid)?.is_some() {}
    drop(offer);
    if let Some(span) = pending { emit(span).map_err(ReduceError::Output)?; }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum ReduceError<E> { Invalid(Invalid), Output(E) }

/// Intersects one display interval with already finalized allowed runs. A cut
/// in its middle produces two fragments without duplicating the logical slot.
#[cfg(test)]
pub(crate) fn display_fragments(display: Span, allowed: impl IntoIterator<Item = Span>) -> impl Iterator<Item = Span> {
    allowed.into_iter().filter_map(move |span| display.intersect(span))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(value: i64) -> SessionTimeUs { SessionTimeUs(value) }
    fn span(start: i64, end: i64) -> Span { Span::new(t(start), t(end)).unwrap() }
    fn event(revision: u64, start: i64, end: i64, eligibility: Eligibility) -> Evidence {
        Evidence { revision, scope: Scope::Admission(1), bounds: Bounds::new(t(start), t(end)).unwrap(), received: t(100), eligibility, settled_by: None }
    }
    fn reduce(mut input: Vec<Evidence>) -> Vec<Span> {
        input.sort_by_key(|e| (e.bounds.earliest, e.bounds.latest, e.revision));
        let mut output = Vec::new();
        let mut ends = input.clone(); ends.sort_by_key(|e| (e.bounds.latest, e.bounds.earliest, e.revision));
        allowed_runs(1, span(0, 100), 99, input, ends.clone(), ends, |s| { output.push(s); Ok::<_, ()>(()) }).unwrap();
        output
    }
    #[test]
    fn delayed_return_preserves_tail_and_a_later_discovered_allowed_island() {
        use Eligibility::*;
        let original = vec![event(1, 0, 0, Allowed), event(2, 20, 20, Forbidden), event(3, 80, 80, Allowed)];
        assert_eq!(reduce(original.clone()), vec![span(0, 20), span(80, 100)]);
        let mut final_evidence = original;
        final_evidence.extend([event(4, 40, 40, Allowed), event(5, 60, 60, Forbidden)]);
        assert_eq!(reduce(final_evidence), vec![span(0, 20), span(40, 60), span(80, 100)]);
    }
    #[test]
    fn uncertainty_does_not_invent_an_order_or_a_zero_width_precision() {
        use Eligibility::*;
        assert_eq!(reduce(vec![event(1, 0, 0, Allowed), event(2, 20, 30, Forbidden),
            event(3, 25, 35, Allowed), event(4, 60, 65, Allowed)]), vec![span(0, 20), span(65, 100)]);
        assert_eq!(reduce(vec![event(1, 0, 0, Allowed), event(2, 20, 30, Allowed)]), vec![span(0, 100)]);
        assert_eq!(reduce(vec![event(1, 0, 0, Allowed), event(2, 0, 80, Unknown), event(3, 90, 90, Allowed)]), vec![span(90, 100)]);
    }
    #[test]
    fn later_checked_snapshot_resolves_ambiguity_inside_an_overlap_group() {
        use Eligibility::*;
        assert_eq!(reduce(vec![event(1, 0, 0, Allowed), event(2, 4, 36, Forbidden),
            event(3, 14, 46, Allowed), event(4, 40, 40, Allowed)]), vec![span(0, 4), span(40, 100)]);
    }
    #[test]
    fn first_uncertain_allowed_does_not_authorize_its_unobserved_prefix() {
        assert_eq!(reduce(vec![event(1, 20, 30, Eligibility::Allowed)]), vec![span(30, 100)]);
        assert!(reduce(vec![event(1, 20, 110, Eligibility::Allowed)]).is_empty());
    }

    #[test]
    fn global_allowed_does_not_open_an_unobserved_resumed_admission() {
        let global = Evidence { scope: Scope::Attempt, ..event(1, 0, 0, Eligibility::Allowed) };
        assert!(reduce(vec![global]).is_empty());
        assert_eq!(reduce(vec![global, event(2, 20, 30, Eligibility::Allowed)]), vec![span(30, 100)]);
    }

    #[test]
    fn interval_candidates_match_exhaustive_small_histories() {
        let ranges = [(0, 0), (0, 2), (1, 3), (3, 3)];
        for a in ranges { for b in ranges { for c in ranges { for mask in 0..8 {
            let events = [a, b, c].into_iter().enumerate().map(|(i, (lo, hi))|
                event(i as u64 + 1, lo, hi, if mask & (1 << i) == 0 { Eligibility::Allowed } else { Eligibility::Forbidden }))
                .collect::<Vec<_>>();
            let actual = reduce(events.clone());
            for point in 0..4 {
                let mut every_history_allows = true;
                for x in a.0..=a.1 { for y in b.0..=b.1 { for z in c.0..=c.1 {
                    let times = [x, y, z];
                    let latest = times.into_iter().filter(|time| 2 * time <= 2 * point + 1).max();
                    // Equal exact times have no proven last order: all tied
                    // alternatives must allow. No completed event means unknown.
                    let allows = latest.is_some_and(|last| times.iter().enumerate()
                        .filter(|(_, time)| **time == last).all(|(i, _)| events[i].eligibility == Eligibility::Allowed));
                    every_history_allows &= allows;
                } } }
                assert_eq!(actual.iter().any(|s| s.contains_point(t(point))), every_history_allows,
                    "bounds={a:?}/{b:?}/{c:?} states={mask} point={point}");
            }
        } } } }
    }
    #[test]
    fn one_logical_slot_can_have_two_retained_display_fragments() {
        assert_eq!(display_fragments(span(10, 90), [span(0, 20), span(80, 100)]).collect::<Vec<_>>(),
            vec![span(10, 20), span(80, 90)]);
        assert!(!span(10, 20).contains_point(t(20)));
    }
    #[test]
    fn another_admission_and_unsealed_revision_are_rejected() {
        let mut wrong = event(1, 0, 0, Eligibility::Allowed); wrong.scope = Scope::Admission(2);
        for (events, expected) in [(vec![wrong], Invalid::WrongAdmission),
            (vec![event(2, 0, 0, Eligibility::Allowed)], Invalid::UnsealedRevision)] {
            let result = allowed_runs(1, span(0, 100), 1, events.clone(), events.clone(), events, |_| Ok::<_, ()>(()));
            assert!(matches!(result, Err(ReduceError::Invalid(error)) if error == expected));
        }
    }
}
