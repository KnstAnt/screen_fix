use std::{collections::BTreeMap, time::{Duration, Instant}};

use serde_json::{Value, json};

use crate::{
    capture::frame::MonitorGeometry,
    config::{DisplayKey, ResolvedCaptureConfig},
    protocol::{Evidence, FocusGeneration, GeometryId, MonitorId, PhysicalPoint, PhysicalRect, QpcTick, UnavailableReason,
        ipc::ForegroundAtReceipt},
};

use super::Visit;
use super::super::{clock, display::topology::{Route, BufferTopology}};

pub(in crate::platform::windows) type WindowRoutes =
    (Evidence<GeometryId>, Option<MonitorId>, Vec<(MonitorId, Evidence<GeometryId>)>);

const DISPLAY_REFRESH: Duration = Duration::from_secs(1);

/// The capture routes of the selected displays, their display rows and the
/// current visit's bounds and geometry on those routes. A route change
/// invalidates the visit's geometry.
pub(super) struct DisplayRoutes<'a> {
    config: &'a ResolvedCaptureConfig,
    topology: &'a BufferTopology,
    next_refresh: Instant,
    topology_seen: Option<QpcTick>,
    states: BTreeMap<MonitorId, Route>,
    unavailable: BTreeMap<MonitorId, GeometryId>,
    reconfiguring: BTreeMap<MonitorId, GeometryId>,
    rows: Option<Vec<Value>>,
    displays_unavailable: bool,
    routable: Vec<MonitorGeometry>,
    // Keep disconnected keys across refresh and pause for the whole attempt.
    display_ids: BTreeMap<DisplayKey, MonitorId>,
    displays: Vec<(PhysicalRect, bool, MonitorId)>,
    /// When the current identities, bounds and selection became known.
    displays_since: Option<QpcTick>,
    /// Whether the last placed visit lay only on unselected displays; kept across a pause.
    visit_unselected: Option<bool>,
    /// A change of `visit_unselected` not yet taken.
    unselected_change: Option<bool>,
    /// When the current routes were established.
    since: Option<QpcTick>,
    visit_bounds: Option<(FocusGeneration, PhysicalRect, QpcTick)>,
    single_capture: bool,
}

impl<'a> DisplayRoutes<'a> {
    pub fn new(config: &'a ResolvedCaptureConfig, topology: &'a BufferTopology, now: Instant) -> Self {
        Self {
            config, topology, display_ids: config.display_ids.clone(), next_refresh: now, topology_seen: None, states: BTreeMap::new(), unavailable: BTreeMap::new(),
            reconfiguring: BTreeMap::new(), rows: None, displays_unavailable: false, routable: Vec::new(), displays: Vec::new(), displays_since: None,
            visit_unselected: None, unselected_change: None, since: None,
            visit_bounds: None, single_capture: false,
        }
    }

    /// Forget the routes, the written display rows and the visit geometry at
    /// a pause. The missing and reconfiguring monitors and the display
    /// availability are kept, so a resumed poll reports only their changes.
    pub fn reset(&mut self) {
        self.single_capture = false;
        self.visit_bounds = None;
        self.routable.clear();
        self.displays.clear();
        self.displays_since = None;
        self.since = None;
        self.rows = None;
        self.topology_seen = None;
    }

    pub fn resume(&mut self, now: Instant) {
        self.next_refresh = now;
    }

    /// Whether a display refresh is due at `now` or was `notified`. A due
    /// refresh schedules the next periodic one.
    pub fn due(&mut self, now: Instant, notified: bool) -> bool {
        let due = now >= self.next_refresh || notified;
        if due {
            self.next_refresh = now + DISPLAY_REFRESH;
        }
        due
    }

    pub fn routable(&self) -> &[MonitorGeometry] {
        &self.routable
    }

    fn established_by(&self, at: QpcTick) -> bool {
        self.since.is_some_and(|since| since <= at)
    }

    /// The only route that contains `point`.
    pub fn point_geometry(&self, point: PhysicalPoint) -> Option<GeometryId> {
        let mut captures = self.routable.iter().filter(|capture| capture.bounds.contains(point));
        let geometry = captures.next()?.id;
        captures.next().is_none().then_some(geometry)
    }

    /// The only route that intersects `bounds`.
    pub fn only_geometry(&self, bounds: PhysicalRect) -> Option<GeometryId> {
        let mut candidates = self.routable.iter().filter(|monitor| monitor.bounds.intersects(bounds));
        let geometry = candidates.next()?.id;
        candidates.next().is_none().then_some(geometry)
    }

    pub fn save_geometry(&self, monitor: MonitorId, at: QpcTick) -> Option<GeometryId> {
        if !self.established_by(at) { return None; }
        self.routable.iter().find(|geometry| geometry.id.monitor == monitor).map(|geometry| geometry.id)
    }

    pub fn pointer_route_at(&self, point: PhysicalPoint, at: QpcTick) -> (Evidence<MonitorId>, Evidence<GeometryId>) {
        let monitor = monitor_at(&self.displays, self.displays_since, at, point);
        let geometry = match monitor {
            Evidence::Observed((id, true)) if self.established_by(at) =>
                Evidence::from_option(self.point_geometry(point).filter(|g| g.monitor == id), UnavailableReason::NotObserved),
            Evidence::Observed((_, false)) => Evidence::Unavailable(UnavailableReason::UnselectedMonitor),
            Evidence::Unavailable(UnavailableReason::Ambiguous) =>
                Evidence::Unavailable(unrouted_reason(&self.displays, self.displays_since, at, |bounds| bounds.contains(point))),
            Evidence::Unavailable(reason) => Evidence::Unavailable(reason),
            _ => Evidence::Unavailable(UnavailableReason::NotObserved),
        };
        (monitor.map(|(id, _)| id), geometry)
    }

    /// Select physical targets first. A single usable capture can still
    /// share the window with another display undergoing reconfiguration.
    pub fn window_routes_at(&self, current: Option<Visit>, proof: ForegroundAtReceipt, at: QpcTick)
        -> WindowRoutes {
        let unknown = (Evidence::Unavailable(UnavailableReason::NotObserved), None, Vec::new());
        let Some(visit) = current.filter(|visit| visit.started_at <= at && visit.receipt_proof() == proof)
            else { return unknown; };
        let Some((generation, bounds, observed)) = self.visit_bounds else { return unknown; };
        if generation != visit.generation || observed > at || !self.displays_since.is_some_and(|start| start <= at) {
            return unknown;
        }
        let mut result = unknown;
        for &(display, selected, monitor) in &self.displays {
            if !display.intersects(bounds) { continue; }
            if !selected {
                if result.1.is_none() { result.0 = Evidence::Unavailable(UnavailableReason::UnselectedMonitor); }
                continue;
            }
            let geometry = Evidence::from_option(self.save_geometry(monitor, at), UnavailableReason::NotObserved);
            if result.1.is_none() {
                result.0 = geometry;
                result.1 = Some(monitor);
            } else {
                result.2.push((monitor, geometry));
            }
        }
        result
    }

    /// The routes that the bounds of visit `generation`, observed by `at`, intersect.
    pub fn visit_geometries(&self, generation: FocusGeneration, at: QpcTick) -> Vec<GeometryId> {
        let bounds = self.visit_bounds.filter(|(known, _, observed)| {
            *known == generation && *observed <= at && self.established_by(at)
        });
        bounds.map_or_else(Vec::new, |(_, bounds, _)| {
            self.routable.iter().filter(|monitor| monitor.bounds.intersects(bounds)).map(|monitor| monitor.id).collect()
        })
    }

    pub fn has_visit_geometry(&self) -> bool {
        self.single_capture
    }

    /// Forget the visit's bounds and geometry: the visit or its window moved.
    pub fn forget_visit(&mut self) {
        self.single_capture = false;
        self.visit_bounds = None;
    }

    /// The change of the focused window between only unselected displays
    /// (`true`) and a selected display (`false`) since the last call.
    pub fn take_unselected_change(&mut self) -> Option<bool> {
        self.unselected_change.take()
    }

    pub fn observe_bounds(&mut self, visit: Visit, bounds: Option<PhysicalRect>, measured: QpcTick) {
        if !self.visit_bounds.is_some_and(|(generation, known, _)| generation == visit.generation && Some(known) == bounds) {
            self.visit_bounds = bounds.map(|bounds| (visit.generation, bounds, measured));
        }
        let geometry = bounds.and_then(|bounds| self.only_geometry(bounds));
        // A window can return across two selected displays without a unique frame route.
        let unselected = match bounds {
            Some(_) if geometry.is_some() => Some(false),
            Some(window) => only_unselected(&self.displays, self.displays_since, measured,
                |display| display.intersects(window)),
            None => None,
        };
        if let Some(unselected) = unselected
            && self.visit_unselected.replace(unselected).is_some_and(|previous| previous != unselected)
        {
            self.unselected_change = Some(unselected);
        }
        self.single_capture = geometry.is_some();
    }

    /// Route and display rows for a topology change, or for every route when `forced`.
    pub fn refresh(&mut self, at: QpcTick, rows: &mut Vec<Value>, forced: bool) {
        let Some(snapshot) = self.topology.snapshot() else { return };
        let mut changed = false;
        self.topology.drain_routes(|monitor, route| {
            changed = true;
            match &route {
                Route::Missing(geometry) => {
                    self.reconfiguring.remove(&monitor);
                    if self.unavailable.insert(monitor, *geometry) != Some(*geometry) {
                        rows.push(json!({ "kind": "monitor_missing", "monitor": monitor, "geometry": geometry }));
                    }
                }
                Route::Active(capture) => {
                    self.reconfiguring.remove(&monitor);
                    if self.unavailable.remove(&monitor).is_some() {
                        rows.push(json!({ "kind": "monitor_returned", "monitor": monitor, "geometry": capture.geometry.id }));
                    }
                }
                Route::Reconfiguring(geometry) => {
                    if self.reconfiguring.insert(monitor, *geometry) != Some(*geometry)
                        && !self.unavailable.contains_key(&monitor)
                    {
                        rows.push(json!({ "kind": "display_reconfiguring", "monitor": monitor, "geometry": geometry }));
                    }
                }
            }
            self.states.insert(monitor, route);
        });
        if !forced && !changed && self.topology_seen == Some(snapshot.received) { return; }
        self.topology_seen = Some(snapshot.received);
        if let Some(monitors) = &snapshot.outputs {
            let mut routes = Vec::new();
            let mut bounds = Vec::with_capacity(monitors.len());
            let displays: Vec<_> = monitors.iter().map(|monitor| {
                let selected = self.config.monitors().iter().find(|entry| entry.key == monitor.key);
                let id = display_id(&mut self.display_ids, &monitor.key);
                bounds.push((monitor.bounds, selected.is_some(), id));
                let geometry = selected.and_then(|entry| self.states.get(&entry.id).and_then(Route::capture))
                    .filter(|capture| {
                        capture.geometry.bounds == monitor.bounds && capture.geometry.dpi_x == monitor.dpi_x
                            && capture.geometry.dpi_y == monitor.dpi_y && capture.rotation == monitor.rotation
                            && capture.hdr == monitor.hdr && capture.sdr_white_level == monitor.sdr_white
                            && capture.refresh_numerator == monitor.refresh.map(|refresh| refresh.0)
                            && capture.refresh_denominator == monitor.refresh.map(|refresh| refresh.1)
                    }).map(|capture| capture.geometry);
                routes.extend(geometry);
                json!({
                    "display_key": monitor.key.as_str(), "monitor": id, "selected_monitor": selected.map(|entry| entry.id),
                    "geometry": geometry.map(|value| value.id), "bounds": monitor.bounds,
                    "dpi_x": monitor.dpi_x, "dpi_y": monitor.dpi_y, "refresh": monitor.refresh,
                    "rotation": monitor.rotation, "hdr": monitor.hdr, "primary": monitor.primary,
                    "unavailable": &monitor.unavailable,
                })
            }).collect();
            if self.displays_unavailable || self.rows.as_ref() != Some(&displays) {
                rows.push(json!({ "kind": "display", "available": true, "monitors": &displays }));
                self.rows = Some(displays);
            }
            if self.displays != bounds || self.displays_since.is_none() {
                self.displays = bounds;
                self.displays_since = clock::qpc().ok().map(|sample| sample.max(at));
            }
            if self.routable != routes || self.since.is_none() {
                self.routable = routes;
                self.since = clock::qpc().ok().map(|sample| sample.max(at));
                self.forget_visit();
            }
            self.displays_unavailable = false;
        } else if !self.displays_unavailable {
            self.displays_unavailable = true;
            self.routable.clear();
            self.displays.clear();
            self.displays_since = None;
            self.since = None;
            self.forget_visit();
            rows.push(json!({ "kind": "display", "available": false }));
        }
    }
}

fn display_id(ids: &mut BTreeMap<DisplayKey, MonitorId>, key: &DisplayKey) -> MonitorId {
    if let Some(id) = ids.get(key) { return *id; }
    // The usual IDs are dense. A caller can also supply sparse IDs including u32::MAX.
    let id = ids.values().max().and_then(|last| last.0.checked_add(1)).map(MonitorId)
        .unwrap_or_else(|| (0..=u32::MAX).map(MonitorId)
            .find(|candidate| !ids.values().any(|id| id == candidate)).expect("display ID space exhausted"));
    ids.insert(key.clone(), id);
    id
}

fn monitor_at(displays: &[(PhysicalRect, bool, MonitorId)], since: Option<QpcTick>, at: QpcTick,
    point: PhysicalPoint) -> Evidence<(MonitorId, bool)> {
    if !since.is_some_and(|start| start <= at) { return Evidence::Unavailable(UnavailableReason::NotObserved); }
    let mut hits = displays.iter().filter(|(bounds, _, _)| bounds.contains(point));
    let Some(&(_, selected, id)) = hits.next() else { return Evidence::Unavailable(UnavailableReason::NotObserved); };
    if hits.next().is_some() { return Evidence::Unavailable(UnavailableReason::Ambiguous); }
    Evidence::Observed((id, selected))
}

/// Why a point or window that no route holds at `at` has no geometry:
/// `unselected_monitor` when every display it `hits` is known and not selected
/// (VID-2) by `at` (the displays hold since `since`), otherwise `not_observed`
/// (no display, a selected display without a route, or an earlier event).
fn unrouted_reason(
    displays: &[(PhysicalRect, bool, MonitorId)], since: Option<QpcTick>, at: QpcTick, hits: impl Fn(PhysicalRect) -> bool,
) -> UnavailableReason {
    if only_unselected(displays, since, at, hits) == Some(true) {
        UnavailableReason::UnselectedMonitor
    } else {
        UnavailableReason::NotObserved
    }
}

/// No intersection or no applicable survey leaves the placement unknown.
fn only_unselected(
    displays: &[(PhysicalRect, bool, MonitorId)], since: Option<QpcTick>, at: QpcTick, hits: impl Fn(PhysicalRect) -> bool,
) -> Option<bool> {
    if since? > at { return None; }
    let mut hit = displays.iter().filter(|(bounds, _, _)| hits(*bounds)).peekable();
    hit.peek()?;
    Some(hit.all(|(_, selected, _)| !selected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, right: i32) -> PhysicalRect {
        PhysicalRect::new(left, 0, right, 1080).expect("rect")
    }

    #[test]
    fn display_identity_does_not_require_capture_geometry() {
        use crate::config::{ClipboardMode, ResolvedProfile, SelectedMonitor};
        use crate::platform::windows::display::topology::SurveyOwner;
        let a = DisplayKey::new("A").unwrap();
        let b = DisplayKey::new("B").unwrap();
        let ids = BTreeMap::from([(a.clone(), MonitorId(7)), (b.clone(), MonitorId(2))]);
        let profile = ResolvedProfile::m1_stub(std::num::NonZeroU16::MIN, Vec::new(),
            ClipboardMode::Disabled, Default::default()).unwrap();
        let config = ResolvedCaptureConfig::new("out".into(), vec![SelectedMonitor { id: MonitorId(7), key: a }],
            profile, Vec::new()).unwrap().with_display_ids(&ids).unwrap();
        let (_, _, topology) = SurveyOwner::connect(std::iter::once(MonitorId(7)), Default::default(), Default::default());
        let mut routes = DisplayRoutes::new(&config, &topology, Instant::now());
        routes.displays_since = Some(QpcTick(5));
        routes.displays = vec![(rect(0, 100), true, MonitorId(7)), (rect(100, 200), false, routes.display_ids[&b])];
        assert_eq!(routes.pointer_route_at(PhysicalPoint { x: 30, y: 1 }, QpcTick(5)),
            (Evidence::Observed(MonitorId(7)), Evidence::Unavailable(UnavailableReason::NotObserved)));
        assert_eq!(routes.pointer_route_at(PhysicalPoint { x: 120, y: 1 }, QpcTick(5)),
            (Evidence::Observed(MonitorId(2)), Evidence::Unavailable(UnavailableReason::UnselectedMonitor)));
        routes.reset();
        assert_eq!(routes.display_ids[&b], MonitorId(2));
        assert_eq!(routes.pointer_route_at(PhysicalPoint { x: 120, y: 1 }, QpcTick(6)).0.observed(), None);
    }

    #[test]
    fn keyboard_routes_use_only_the_proven_intersections_at_receipt() {
        use crate::config::{ClipboardMode, ResolvedProfile, SelectedMonitor};
        use crate::platform::windows::display::topology::SurveyOwner;
        use crate::protocol::{GeometryEpoch, WindowId, ipc::ProcessInstance};
        use std::num::NonZeroU32;
        let selected = vec![
            SelectedMonitor { id: MonitorId(1), key: DisplayKey::new("A").unwrap() },
            SelectedMonitor { id: MonitorId(2), key: DisplayKey::new("B").unwrap() },
        ];
        let profile = ResolvedProfile::m1_stub(std::num::NonZeroU16::MIN, Vec::new(),
            ClipboardMode::Disabled, Default::default()).unwrap();
        let config = ResolvedCaptureConfig::new("out".into(), selected, profile, Vec::new()).unwrap();
        let (_, _, topology) = SurveyOwner::connect(config.monitors().iter().map(|m| m.id), Default::default(), Default::default());
        let mut routes = DisplayRoutes::new(&config, &topology, Instant::now());
        let at = QpcTick(10);
        routes.since = Some(at);
        routes.displays_since = Some(at);
        routes.displays = vec![(rect(0, 100), true, MonitorId(1)), (rect(100, 200), true, MonitorId(2)),
            (rect(200, 300), false, MonitorId(3))];
        let a = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(4) };
        let b = GeometryId { monitor: MonitorId(2), epoch: GeometryEpoch(7) };
        routes.routable = vec![
            MonitorGeometry { id: a, bounds: rect(0, 100), dpi_x: None, dpi_y: None },
            MonitorGeometry { id: b, bounds: rect(100, 200), dpi_x: None, dpi_y: None },
        ];
        let visit = Visit { generation: FocusGeneration(1), started_at: QpcTick(1),
            foreground: super::super::WindowProcess { window: WindowId(1), thread: NonZeroU32::MIN,
                process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 } },
            native: None, uia_blocked: None, elevated: None };
        let proof = visit.receipt_proof();
        routes.observe_bounds(visit, Some(rect(50, 250)), at);
        let ready = (Evidence::Observed(a), Some(a.monitor), vec![(b.monitor, Evidence::Observed(b))]);
        assert_eq!(routes.window_routes_at(Some(visit), proof, at), ready);
        let absent = Evidence::Unavailable(UnavailableReason::NotObserved);
        let stale = (absent, None, Vec::new());
        assert_eq!(routes.window_routes_at(Some(visit), proof, QpcTick(9)), stale);
        assert_eq!(routes.window_routes_at(Some(visit), ForegroundAtReceipt { window: WindowId(2), ..proof }, at), stale);
        let second = routes.routable.pop().unwrap();
        routes.observe_bounds(visit, Some(rect(50, 250)), at);
        assert_eq!(routes.window_routes_at(Some(visit), proof, at),
            (Evidence::Observed(a), Some(a.monitor), vec![(b.monitor, absent)]));
        routes.observe_bounds(visit, Some(rect(100, 250)), QpcTick(11));
        assert_eq!(routes.window_routes_at(Some(visit), proof, QpcTick(11)), (absent, Some(b.monitor), Vec::new()));
        routes.routable.push(second);
        routes.since = Some(QpcTick(12));
        assert_eq!(routes.window_routes_at(Some(visit), proof, QpcTick(11)), (absent, Some(b.monitor), Vec::new()));
        assert_eq!(routes.window_routes_at(Some(visit), proof, QpcTick(12)), (Evidence::Observed(b), Some(b.monitor), Vec::new()));
        routes.observe_bounds(visit, Some(rect(200, 250)), QpcTick(12));
        assert_eq!(routes.window_routes_at(Some(visit), proof, QpcTick(12)),
            (Evidence::Unavailable(UnavailableReason::UnselectedMonitor), None, Vec::new()));
    }

    #[test]
    fn identity_survives_replug_and_does_not_follow_the_rectangle() {
        let a = DisplayKey::new("A").unwrap();
        let b = DisplayKey::new("B").unwrap();
        let c = DisplayKey::new("C").unwrap();
        let mut ids = BTreeMap::from([(a.clone(), MonitorId(7)), (b.clone(), MonitorId(2))]);
        let point = PhysicalPoint { x: 120, y: 1 };
        let old = [(rect(0, 100), true, display_id(&mut ids, &a)),
                   (rect(100, 200), false, display_id(&mut ids, &b))];
        assert_eq!(monitor_at(&old, Some(QpcTick(5)), QpcTick(5), point), Evidence::Observed((MonitorId(2), false)));
        let replacement = display_id(&mut ids, &c);
        assert_ne!(replacement, MonitorId(7));
        assert_ne!(replacement, MonitorId(2));
        let new = [(rect(100, 200), false, replacement)];
        assert_eq!(monitor_at(&new, Some(QpcTick(8)), QpcTick(7), point),
            Evidence::Unavailable(UnavailableReason::NotObserved));
        assert_eq!(monitor_at(&new, Some(QpcTick(8)), QpcTick(8), point), Evidence::Observed((replacement, false)));
        assert_eq!(display_id(&mut ids, &b), MonitorId(2));
        assert_eq!(monitor_at(&[old[1], new[0]], Some(QpcTick(8)), QpcTick(8), point),
            Evidence::Unavailable(UnavailableReason::Ambiguous));
    }

    #[test]
    fn return_across_two_selected_displays_needs_no_unique_geometry() {
        let displays = [(rect(0, 100), false, MonitorId(0)), (rect(100, 200), true, MonitorId(1)), (rect(200, 300), true, MonitorId(2))];
        let placement = |window, at| only_unselected(&displays, Some(QpcTick(10)), QpcTick(at),
            |display| display.intersects(window));
        assert_eq!(placement(rect(0, 100), 10), Some(true));
        assert_eq!(placement(rect(150, 250), 11), Some(false));
        assert_eq!(placement(rect(50, 150), 12), Some(false));
        assert_eq!(placement(rect(300, 400), 13), None);
        assert_eq!(placement(rect(150, 250), 9), None);
    }

    /// A point or window only on known unselected displays is `unselected_monitor`.
    #[test]
    fn unrouted_reasons() {
        let displays = [(rect(0, 1920), true, MonitorId(0)), (rect(1920, 3840), false, MonitorId(1)), (rect(3840, 5760), false, MonitorId(2))];
        let (since, at) = (Some(QpcTick(100)), QpcTick(100));
        let point = |x| move |bounds: PhysicalRect| bounds.contains(PhysicalPoint { x, y: 10 });
        assert_eq!(unrouted_reason(&displays, since, at, point(2000)), UnavailableReason::UnselectedMonitor);
        assert_eq!(unrouted_reason(&displays, since, at, point(100)), UnavailableReason::NotObserved);
        assert_eq!(unrouted_reason(&displays, since, at, point(-5)), UnavailableReason::NotObserved);
        assert_eq!(unrouted_reason(&[], since, at, point(2000)), UnavailableReason::NotObserved);
        let window = |left, right| move |bounds: PhysicalRect| bounds.intersects(rect(left, right));
        assert_eq!(unrouted_reason(&displays, since, at, window(3000, 4000)), UnavailableReason::UnselectedMonitor);
        assert_eq!(unrouted_reason(&displays, since, at, window(1800, 2500)), UnavailableReason::NotObserved);
        // An event before the displays took their bounds and selection.
        assert_eq!(unrouted_reason(&displays, since, QpcTick(99), point(2000)), UnavailableReason::NotObserved);
        assert_eq!(unrouted_reason(&displays, None, at, point(2000)), UnavailableReason::NotObserved);
        assert_eq!(serde_json::to_value(UnavailableReason::UnselectedMonitor).ok(),
            Some(serde_json::Value::from("unselected_monitor")));
    }
}
