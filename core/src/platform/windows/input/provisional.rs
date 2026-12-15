//! Provisional still requests of the bounded input prefix: the private
//! envelopes opened as input is matched, resolved as its rows are published.

use std::collections::BTreeMap;

use crate::{
    capture::{
        input::{Action, WheelAxis, HeldInput, InputGap, PendingInput, PointerEvidence, ProvisionalInputChange},
        observation::{ProvisionalInputKind, ProvisionalInputObservation},
    },
    package::outcome::LossReason,
    platform::windows::controller::Receipt,
    protocol::{
        AdmissionEpoch, DeviceId, Evidence, FocusGeneration, GeometryId, MonitorId, ObservationId, PhysicalPoint,
        QpcTick, RecordTime, SessionTimeUs, UnavailableReason, ipc::{ForegroundAtReceipt, elevated::VisitBinding},
    },
    util::raise,
};

use super::ProbeError;
use super::super::{context::Context, still_rows, stills};

/// Pointer rest after the last motion that triggers a pointer-rest still.
const POINTER_REST_US: i64 = 500_000;
/// Motion idle time before a motion opens a pre-motion observation (IMG-2).
const MOTION_IDLE_US: i64 = 300_000;

/// Input matching owns metadata and journal reservations until classification.
pub(super) struct ProvisionalRequests {
    pending: BTreeMap<ObservationId, PrivateRequest>,
    endpoints: BTreeMap<MonitorId, stills::Requests>,
    rows: still_rows::Rows,
    motion: Option<MotionRest>,
    /// The latest hook motion receipt, for the IMG-2 pre-motion idle condition.
    last_motion: Option<SessionTimeUs>,
    // Only failed routes lack a CPU burst owner. Keep the last tick of
    // each such stream to distinguish a first tick from a continuation.
    unrouted_ticks: Vec<(Option<MonitorId>, Option<DeviceId>, WheelAxis, SessionTimeUs)>,
}

struct MotionRest {
    point: PhysicalPoint,
    proof: ForegroundAtReceipt,
    focus: FocusGeneration,
    admission: AdmissionEpoch,
    last: SessionTimeUs,
}

struct PrivateRequest {
    envelope: ProvisionalInputObservation,
    source: Option<VisitBinding>,
    source_ready: bool,
    rows: Option<stills::EarlyRows>,
    additional: Vec<(MonitorId, Evidence<GeometryId>, stills::EarlyRows)>,
}

impl ProvisionalRequests {
    pub(super) fn new(endpoints: BTreeMap<MonitorId, stills::Requests>, rows: still_rows::Rows) -> Self {
        Self { pending: BTreeMap::new(), endpoints, rows, motion: None, last_motion: None, unrouted_ticks: Vec::new() }
    }

    pub(super) fn advance(&self, before: SessionTimeUs, input_live: bool) {
        let local = self.pending.values().map(|entry| entry.envelope.time.recv_t_us).min();
        let certified = local.map_or(before, |local| local.min(before));
        for endpoint in self.endpoints.values() {
            endpoint.input_progress(certified, input_live);
        }
        self.rows.advance(certified);
    }

    fn mark_action(&self, at: SessionTimeUs, monitor: Option<MonitorId>, kind: ProvisionalInputKind) {
        if kind == ProvisionalInputKind::PreMotion { return; }
        if let Some(id) = monitor {
            if let Some(endpoint) = self.endpoints.get(&id) { endpoint.action(at); }
            return;
        }
        // Unknown routing cannot certify quiet on any selected monitor.
        for endpoint in self.endpoints.values() {
            endpoint.action(at);
        }
    }

    pub(super) fn activity(&self, at: SessionTimeUs) {
        for endpoint in self.endpoints.values() {
            endpoint.activity(at);
        }
    }

    pub(super) fn pointer_moved(&mut self, at: SessionTimeUs, admission: AdmissionEpoch, proof: ForegroundAtReceipt,
        focus: Option<FocusGeneration>, pointer: Option<PointerEvidence>,
    ) {
        self.activity(at);
        self.motion = focus.zip(pointer).and_then(|(focus, pointer)| {
            let Evidence::Observed(point) = pointer.event_position else { return None };
            Some(MotionRest { point, proof, focus, admission, last: at })
        });
    }

    /// A reopening starts without pointer rest or earlier scroll ticks.
    pub(super) fn clear_motion(&mut self) {
        self.motion = None;
        self.unrouted_ticks.clear();
    }

    pub(super) fn poll_pointer_rest(&mut self, context: &mut Context<'_>, receipt: Receipt, observed: QpcTick, source: Option<VisitBinding>)
        -> Result<(), ProbeError>
    {
        let now = receipt.clock.time(observed)?;
        let Some(motion) = self.motion.take_if(|motion| now.0.saturating_sub(motion.last.0) >= POINTER_REST_US) else {
            return Ok(());
        };
        if motion.admission != receipt.boundary.epoch || !context.is_current(motion.proof, Some(motion.focus)) {
            return Ok(());
        }
        // IMG-2 selects at rest, even if capture was reconfiguring during motion.
        let (monitor, route) = context.pointer_route_at(motion.point, observed);
        if route == Evidence::Unavailable(UnavailableReason::UnselectedMonitor) { return Ok(()); }
        let reservation = self.rows.reserve_public(now, None);
        let Evidence::Observed(geometry) = route else {
            if let Some(row) = reservation {
                row.finish(stills::StillRow::unrouted(stills::Trigger::PointerRest, stills::Role::Image,
                    now, route, motion.admission, monitor.observed()));
            }
            return Ok(());
        };
        let Some(endpoint) = self.endpoints.get(&geometry.monitor) else { return Ok(()) };
        let pointer = context.pointer_query(motion.point, geometry, receipt.clock, observed, None)?;
        endpoint.pointer_rest(stills::Rest { reservation, at: now, admission: motion.admission,
            geometry, proof: motion.proof, visit: source, pointer });
        Ok(())
    }

    fn first_unrouted_tick(&mut self, monitor: Option<MonitorId>, device: Option<DeviceId>, axis: WheelAxis,
        at: SessionTimeUs) -> bool {
        self.unrouted_ticks.retain(|&(_, _, _, last)| at.0.saturating_sub(last.0) < stills::SCROLL_US);
        if let Some((_, _, _, last)) = self.unrouted_ticks.iter_mut()
            .find(|(m, d, a, _)| (*m, *d, *a) == (monitor, device, axis)) {
            *last = at;
            return false;
        }
        self.unrouted_ticks.push((monitor, device, axis, at));
        true
    }

    pub(super) fn choose(&self, input: &HeldInput, geometry: Evidence<GeometryId>, proof: ForegroundAtReceipt, kind: ProvisionalInputKind)
        -> Option<ObservationId>
    {
        let correlated = &input.normalized.correlated;
        // A matched key belongs to its earlier record. A partner can have
        // the same first geometry but a different set after a window move.
        if matches!(correlated.first.action, Action::Key(_)) {
            return correlated.first.observation;
        }
        correlated.slots()
            .filter_map(|slot| slot.observation)
            .filter_map(|id| self.pending.get(&id).map(|entry| (id, entry)))
            .filter(|(_, entry)| entry.envelope.kind == kind)
            .max_by_key(|(_, entry)| (entry.envelope.geometry == geometry && entry.envelope.foreground_at_receipt == Some(proof)
                    && entry.source_ready && entry.rows.is_some(), entry.envelope.device.is_some(),
                std::cmp::Reverse(entry.envelope.time.recv_t_us)))
            .map(|(id, _)| id)
    }

    pub(super) fn complete_action(
        &mut self, id: Option<ObservationId>, geometry: Evidence<GeometryId>, monitor: Option<MonitorId>, proof: ForegroundAtReceipt,
        device: Option<DeviceId>, time: RecordTime, kind: ProvisionalInputKind, admission: AdmissionEpoch,
    ) -> Option<crate::package::journal::EventLinks> {
        let at = time.recv_t_us;
        // The hook can resolve a provisional raw packet to an excluded display.
        // Consume its private entry without reporting a missing reservation.
        if geometry == Evidence::Unavailable(UnavailableReason::UnselectedMonitor) {
            if let Some(id) = id { self.resolve(id); }
            return None;
        }
        self.mark_action(time.source_t_us.unwrap_or(at), monitor, kind);
        let Some(mut entry) = id.and_then(|id| self.pending.remove(&id)) else {
            for _ in 0..stills::trigger_rows(kind) {
                self.rows.note_loss(at, LossReason::RetentionUnavailable);
            }
            return None;
        };
        let Some(rows) = entry.rows.take() else { return None; };
        // Raw-only cursor evidence is downgraded during normalization.
        // It cannot supply an observed monitor or a capture.
        let same_geometry = entry.envelope.geometry == geometry || matches!(geometry,
            Evidence::Uncertain { value, .. } if entry.envelope.geometry == Evidence::Observed(value));
        let matches_receipt = same_geometry && entry.envelope.admission == admission
            && entry.envelope.foreground_at_receipt == Some(proof);
        if !matches_receipt { return None; }
        let mut links = Vec::new();
        let mut request = entry.envelope;
        // Use the published action's time, including a fitted HID Scan Time.
        request.time = time;
        request.device = device;
        let primary = monitor;
        let targets = std::iter::once((monitor, geometry, rows))
            .chain(entry.additional.into_iter().map(|(monitor, target, rows)| (Some(monitor), target, rows)));
        for (monitor, target, rows) in targets {
            if monitor != primary {
                self.mark_action(time.source_t_us.unwrap_or(at), monitor, kind);
            }
            request.geometry = target;
            let Evidence::Observed(id) = target else {
                if !entry.source_ready { continue; }
                if let ProvisionalInputKind::Scroll { axis } = kind
                    && !self.first_unrouted_tick(monitor, device, axis, time.source_t_us.unwrap_or(at)) { continue; }
                rows.append_input_links(at, &mut links);
                rows.unrouted(request, monitor);
                continue;
            };
            rows.append_input_links(at, &mut links);
            let Some(endpoint) = self.endpoints.get(&id.monitor) else { continue; };
            if !entry.source_ready { continue; }
            if let ProvisionalInputKind::Scroll { axis } = kind {
                self.unrouted_ticks.retain(|&(m, d, a, _)| (m, d, a) != (monitor, device, axis));
            }
            let scroll_links = std::array::from_fn(|_| {
                matches!(kind, ProvisionalInputKind::Scroll { .. }).then(|| {
                    let key = std::sync::Arc::new(entry.envelope.time.recv_t_us);
                    let link = key.clone();
                    links.push(key);
                    link
                })
            });
            endpoint.recognized(request, entry.source, rows, scroll_links);
        }
        (!links.is_empty()).then_some(links)
    }

    pub(super) fn stage(&mut self, change: ProvisionalInputChange, source: Option<VisitBinding>,
        additional: &[(MonitorId, Evidence<GeometryId>)]) {
        match change {
            ProvisionalInputChange::Opened(request) => {
                // IMG-2: only the first motion after the idle period opens a
                // pre-motion envelope. Later motion stays pending without an
                // envelope or still rows, so its publication reserves nothing.
                let at = request.time.recv_t_us;
                let opens = request.kind != ProvisionalInputKind::PreMotion || {
                    let previous = self.last_motion;
                    raise(&mut self.last_motion, at);
                    previous.is_none_or(|last| at.0.saturating_sub(last.0) >= MOTION_IDLE_US)
                };
                if request.geometry == Evidence::Unavailable(UnavailableReason::UnselectedMonitor) { return; }
                let source = source.filter(|_| opens);
                let rows = opens.then(|| stills::EarlyRows::reserve(&self.rows, at, request.kind));
                let additional = additional.iter().map(|&(monitor, target)| (monitor, target, stills::EarlyRows::reserve(&self.rows, at, request.kind))).collect();
                self.pending.insert(request.id, PrivateRequest { envelope: request, source, source_ready: source.is_none(), rows, additional });
            }
            ProvisionalInputChange::Dropped(id) => self.resolve(id),
        }
    }

    pub(super) fn open_deferred(&mut self, source: VisitBinding, before: SessionTimeUs) {
        for entry in self.pending.values_mut() {
            if entry.source == Some(source) && entry.envelope.time.recv_t_us < before {
                entry.source_ready = true;
            }
        }
    }

    /// End a provisional request. Its journal outcome is accounted by the
    /// publication owner. This entry owns no frames.
    pub(super) fn resolve(&mut self, id: ObservationId) {
        self.pending.remove(&id);
    }

    pub(super) fn note_gap(&mut self, gap: InputGap) {
        for endpoint in self.endpoints.values() {
            endpoint.action(gap.last());
        }
    }

    /// End the provisional requests of `records`.
    pub(super) fn resolve_records<'a>(&mut self, records: impl IntoIterator<Item = &'a PendingInput>) {
        for id in records.into_iter().filter_map(|record| record.observation) {
            self.resolve(id);
        }
    }

    pub(super) fn retire_except(&mut self, input: &HeldInput, permit: Option<ObservationId>) {
        let input = &input.normalized.correlated;
        for slot in input.slots() {
            if let Some(id) = slot.observation.filter(|id| Some(*id) != permit) {
                self.resolve(id);
            }
        }
    }

    pub(super) fn retire_input(&mut self, input: HeldInput) {
        let input = &input.normalized.correlated;
        self.resolve_records(input.slots());
    }
}

#[cfg(test)]
#[test]
fn excluded_display_never_requests_an_image_or_keeps_a_provisional_link() {
    use crate::protocol::{WindowId, ipc::ProcessInstance};
    let (mut lanes, _journal) = still_rows::StillJournal::new(1, Default::default());
    let mut requests = ProvisionalRequests::new(BTreeMap::new(), lanes.pop().unwrap());
    let proof = ForegroundAtReceipt {
        window: WindowId(1), process: ProcessInstance { pid: std::num::NonZeroU32::MIN, creation_filetime: 1 }, focus: None,
    };
    let excluded = Evidence::Unavailable(UnavailableReason::UnselectedMonitor);
    let mut request = ProvisionalInputObservation {
        id: ObservationId(1), admission: AdmissionEpoch(1),
        time: RecordTime { recv_t_us: SessionTimeUs(1), source_t_us: None, source_uncertainty_us: None, coarse: None },
        kind: ProvisionalInputKind::PreAction, geometry: excluded,
        device: None,
        foreground_at_receipt: Some(proof),
    };
    requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
    assert!(requests.pending.is_empty());
    assert!(requests.complete_action(None, excluded, None, proof, None, request.time, request.kind, request.admission).is_none());
    request.geometry = Evidence::Unavailable(UnavailableReason::NotObserved);
    requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
    assert!(requests.pending[&request.id].rows.is_some());
    assert!(requests.complete_action(Some(request.id), excluded, None, proof, None,
        request.time, request.kind, request.admission).is_none());
    assert!(requests.pending.is_empty());
}

#[cfg(test)]
#[test]
fn one_key_dispatches_independent_rows_per_monitor() {
    use crate::protocol::{GeometryEpoch, WindowId, ipc::ProcessInstance};
    let (mut lanes, mut journal) = still_rows::StillJournal::new(4, Default::default());
    let (tx_a, mut a) = stills::Stills::new(lanes.pop().unwrap(), Default::default());
    let (tx_b, mut b) = stills::Stills::new(lanes.pop().unwrap(), Default::default());
    let (tx_c, mut c) = stills::Stills::new(lanes.pop().unwrap(), Default::default());
    let left = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) };
    let right = GeometryId { monitor: MonitorId(2), epoch: GeometryEpoch(3) };
    let mut requests = ProvisionalRequests::new(BTreeMap::from([
        (left.monitor, tx_a), (right.monitor, tx_b), (MonitorId(3), tx_c),
    ]), lanes.pop().unwrap());
    let proof = ForegroundAtReceipt {
        window: WindowId(1), process: ProcessInstance { pid: std::num::NonZeroU32::MIN, creation_filetime: 1 }, focus: None,
    };
    for (n, kind, expected) in [(1, ProvisionalInputKind::PreAction, 2), (2, ProvisionalInputKind::Next, 4)] {
        let time = RecordTime { recv_t_us: SessionTimeUs(n as i64), source_t_us: Some(SessionTimeUs(0)),
            source_uncertainty_us: None, coarse: None };
        let request = ProvisionalInputObservation {
            id: ObservationId(n), admission: AdmissionEpoch(1), time, kind, geometry: Evidence::Observed(left),
            device: None,
            foreground_at_receipt: Some(proof),
        };
        requests.stage(ProvisionalInputChange::Opened(request), None, &[(right.monitor, Evidence::Observed(right))]);
        // The raw partner has a device and would normally win. Its later
        // window placement must not replace the original second monitor.
        let mut partner = request;
        partner.id = ObservationId(10 + n);
        partner.device = Some(DeviceId(2));
        partner.time.recv_t_us = SessionTimeUs(n as i64 + 1);
        requests.stage(ProvisionalInputChange::Opened(partner), None, &[]);
        use crate::capture::input::{PhysicalHeld, test_support::{collected, observe_packet}};
        use crate::protocol::ipc::{HookKey, InputSample};
        let sample = InputSample::HookKey(HookKey { virtual_key: 65, scan_code: 30,
            flags: if n == 1 { 0 } else { 0x80 }, message: 0, extra_information: 0 });
        let mut input = observe_packet(&mut PhysicalHeld::default(), collected(sample, n as i64, None));
        let correlated = &mut input.normalized.correlated;
        correlated.first.observation = Some(request.id);
        let mut other = correlated.first.clone();
        other.observation = Some(partner.id);
        correlated.partners.push(other);
        let chosen = requests.choose(&input, request.geometry, proof, kind);
        assert_eq!(chosen, Some(request.id));
        requests.retire_except(&input, chosen);
        let links = requests.complete_action(chosen, request.geometry, Some(left.monitor), proof, None, time, kind, request.admission).unwrap();
        assert!(requests.pending.is_empty());
        assert_eq!(links.len(), expected);
        for (i, key) in links.iter().enumerate() {
            assert!(links[..i].iter().all(|other| !std::sync::Arc::ptr_eq(key, other)));
        }
        for (owner, geometry) in [(&mut a, left), (&mut b, right)] {
            let item = owner.take_test_opening().unwrap();
            assert_eq!(item.geometry, Evidence::Observed(geometry));
            assert_eq!((item.time, item.kind, item.admission), (time, kind, request.admission));
            assert!(owner.take_test_opening().is_none());
        }
        assert!(c.take_test_opening().is_none());
        let absent = Evidence::Unavailable(UnavailableReason::NotObserved);
        requests.stage(ProvisionalInputChange::Opened(request), None, &[(right.monitor, absent)]);
        let mixed = requests.complete_action(Some(request.id), request.geometry, Some(left.monitor), proof,
            None, time, kind, request.admission).unwrap();
        assert_eq!(mixed.len(), expected);
        assert_eq!(a.take_test_opening().unwrap().geometry, request.geometry);
        assert!(b.take_test_opening().is_none());
        let rows = journal.take_test_rows();
        assert_eq!(rows.len(), expected / 2);
        for row in rows {
            assert_eq!(row["monitor"], 2);
            assert_eq!(row["reason"], "capture_geometry_unavailable");
        }
    }
}

#[cfg(test)]
#[test]
fn routing_failure_is_a_complete_result_only_for_a_confirmed_trigger() {
    use crate::protocol::{WindowId, ipc::ProcessInstance};
    let (mut lanes, mut journal) = still_rows::StillJournal::new(1, Default::default());
    let mut requests = ProvisionalRequests::new(BTreeMap::new(), lanes.pop().unwrap());
    let proof = ForegroundAtReceipt {
        window: WindowId(1), process: ProcessInstance { pid: std::num::NonZeroU32::MIN, creation_filetime: 1 }, focus: None,
    };
    let absent = Evidence::Unavailable(UnavailableReason::NotObserved);
    let mut request = ProvisionalInputObservation {
        id: ObservationId(1), admission: AdmissionEpoch(1),
        time: RecordTime { recv_t_us: SessionTimeUs(1), source_t_us: None, source_uncertainty_us: None, coarse: None },
        kind: ProvisionalInputKind::PreAction, geometry: absent,
        device: None,
        foreground_at_receipt: Some(proof),
    };
    requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
    requests.resolve(request.id);
    assert!(journal.take_test_rows().is_empty());
    requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
    let links = requests.complete_action(Some(request.id), absent, None, proof, None, request.time,
        request.kind, request.admission).unwrap();
    assert_eq!(links.len(), 1);
    let rows = journal.take_test_rows();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["kind"], "still_dropped");
    assert_eq!(row["reason"], "monitor_routing_unknown");
    assert!(row["monitor"].is_null() && row["geometry"].is_null() && row["file"].is_null());
    assert_eq!(row["geometry_evidence"]["detail"], "not_observed");
    assert!(row.get("seen_obs_id").unwrap().is_null());
    assert!(row.get("seen_outcome").is_none());
    request.kind = ProvisionalInputKind::Next;
    requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
    let links = requests.complete_action(Some(request.id), absent, Some(MonitorId(2)), proof, None,
        request.time, request.kind, request.admission).unwrap();
    assert_eq!(links.len(), 2);
    let rows = journal.take_test_rows();
    assert_eq!(rows.len(), 2);
    for (row, trigger) in rows.iter().zip(["next", "settled"]) {
        assert_eq!(row["trigger"], trigger);
        assert_eq!(row["monitor"], 2);
        assert_eq!(row["reason"], "capture_geometry_unavailable");
        assert!(row["geometry"].is_null() && row["file"].is_null());
    }
    request.kind = ProvisionalInputKind::PreMotion;
    for (tick, opens) in [(1, true), (300_000, false), (600_000, true)] {
        request.time.recv_t_us = SessionTimeUs(tick);
        requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
        assert_eq!(requests.pending[&request.id].rows.is_some(), opens);
        requests.resolve(request.id);
    }
    request.kind = ProvisionalInputKind::Scroll { axis: WheelAxis::Vertical };
    for (tick, first) in [(1, true), (300_000, false), (600_000, true)] {
        request.time.recv_t_us = SessionTimeUs(tick);
        requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
        let links = requests.complete_action(Some(request.id), absent, None, proof, None, request.time,
            request.kind, request.admission);
        assert_eq!(links.is_some(), first);
        assert_eq!(journal.take_test_rows().len(), usize::from(first));
    }
}
