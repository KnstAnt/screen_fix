use std::{collections::BTreeMap, time::{Duration, Instant}};

use serde_json::{Value, json};

use crate::{
    capture::frame::MonitorGeometry,
    config::ResolvedCaptureConfig,
    protocol::{Evidence, FocusGeneration, GeometryId, MonitorId, PhysicalPoint, PhysicalRect, QpcTick, UnavailableReason,
        ipc::ForegroundAtReceipt},
};

use super::Visit;
use super::super::{clock, display::topology::{Route, BufferTopology}};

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
    /// The bounds of every display in the last snapshot and whether it is selected.
    displays: Vec<(PhysicalRect, bool)>,
    /// When `displays` took their current bounds and selection.
    displays_since: Option<QpcTick>,
    /// Whether the last placed visit lay only on unselected displays; kept across a pause.
    visit_unselected: Option<bool>,
    /// A change of `visit_unselected` not yet taken.
    unselected_change: Option<bool>,
    /// When the current routes were established.
    since: Option<QpcTick>,
    visit_bounds: Option<(FocusGeneration, PhysicalRect, QpcTick)>,
    visit_geometry: Option<(FocusGeneration, GeometryId, QpcTick)>,
}

impl<'a> DisplayRoutes<'a> {
    pub fn new(config: &'a ResolvedCaptureConfig, topology: &'a BufferTopology, now: Instant) -> Self {
        Self {
            config, topology, next_refresh: now, topology_seen: None, states: BTreeMap::new(), unavailable: BTreeMap::new(),
            reconfiguring: BTreeMap::new(), rows: None, displays_unavailable: false, routable: Vec::new(), displays: Vec::new(), displays_since: None,
            visit_unselected: None, unselected_change: None, since: None,
            visit_bounds: None, visit_geometry: None,
        }
    }

    /// Forget the routes, the written display rows and the visit geometry at
    /// a pause. The missing and reconfiguring monitors and the display
    /// availability are kept, so a resumed poll reports only their changes.
    pub fn reset(&mut self) {
        self.visit_geometry = None;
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

    pub fn pointer_geometry_at(&self, point: PhysicalPoint, at: QpcTick) -> Evidence<GeometryId> {
        if !self.established_by(at) {
            return Evidence::Unavailable(UnavailableReason::NotObserved);
        }
        Evidence::from_option(self.point_geometry(point),
            unrouted_reason(&self.displays, self.displays_since, at, |bounds| bounds.contains(point)))
    }

    /// The geometry of the `current` visit observed by `at`, if `proof` is that visit.
    pub fn window_geometry_at(&self, current: Option<Visit>, proof: ForegroundAtReceipt, at: QpcTick) -> Evidence<GeometryId> {
        let proven = |generation: FocusGeneration, observed: QpcTick| observed <= at
            && current.is_some_and(|visit| visit.generation == generation && visit.started_at <= at
                && visit.receipt_proof() == proof);
        let Some((generation, geometry, observed)) = self.visit_geometry else {
            let reason = self.visit_bounds
                .filter(|(generation, _, observed)| proven(*generation, *observed) && self.established_by(at))
                .map_or(UnavailableReason::NotObserved,
                    |(_, window, _)| unrouted_reason(&self.displays, self.displays_since, at,
                        |bounds| bounds.intersects(window)));
            return Evidence::Unavailable(reason);
        };
        if proven(generation, observed) {
            Evidence::Observed(geometry)
        } else {
            Evidence::Unavailable(UnavailableReason::NotObserved)
        }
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
        self.visit_geometry.is_some()
    }

    /// Forget the visit's bounds and geometry: the visit or its window moved.
    pub fn forget_visit(&mut self) {
        self.visit_geometry = None;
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
        if let Some(geometry) = geometry {
            if !self.visit_geometry.is_some_and(|(generation, id, _)| generation == visit.generation && id == geometry) {
                self.visit_geometry = Some((visit.generation, geometry, measured));
            }
        } else {
            self.visit_geometry = None;
        }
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
                bounds.push((monitor.bounds, selected.is_some()));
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
                    "display_key": monitor.key.as_str(), "selected_monitor": selected.map(|entry| entry.id),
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

/// Why a point or window that no route holds at `at` has no geometry:
/// `unselected_monitor` when every display it `hits` is known and not selected
/// (VID-2) by `at` (the displays hold since `since`), otherwise `not_observed`
/// (no display, a selected display without a route, or an earlier event).
fn unrouted_reason(
    displays: &[(PhysicalRect, bool)], since: Option<QpcTick>, at: QpcTick, hits: impl Fn(PhysicalRect) -> bool,
) -> UnavailableReason {
    if only_unselected(displays, since, at, hits) == Some(true) {
        UnavailableReason::UnselectedMonitor
    } else {
        UnavailableReason::NotObserved
    }
}

/// No intersection or no applicable survey leaves the placement unknown.
fn only_unselected(
    displays: &[(PhysicalRect, bool)], since: Option<QpcTick>, at: QpcTick, hits: impl Fn(PhysicalRect) -> bool,
) -> Option<bool> {
    if since? > at { return None; }
    let mut hit = displays.iter().filter(|(bounds, _)| hits(*bounds)).peekable();
    hit.peek()?;
    Some(hit.all(|(_, selected)| !selected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, right: i32) -> PhysicalRect {
        PhysicalRect::new(left, 0, right, 1080).expect("rect")
    }

    #[test]
    fn return_across_two_selected_displays_needs_no_unique_geometry() {
        let displays = [(rect(0, 100), false), (rect(100, 200), true), (rect(200, 300), true)];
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
        let displays = [(rect(0, 1920), true), (rect(1920, 3840), false), (rect(3840, 5760), false)];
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
