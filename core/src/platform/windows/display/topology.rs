use std::{
    cell::RefCell,
    collections::BTreeMap,
    num::NonZeroU32,
    sync::Arc,
};

use crate::{
    config::DisplayKey,
    package::metadata::MonitorCapture,
    protocol::{GeometryId, MonitorId, PhysicalRect, QpcTick},
};

use super::{AdapterId, Monitor, Survey, survey};
use crate::platform::windows::{ProbeError, clock, stage};

#[derive(Clone, PartialEq, Eq)]
pub(in crate::platform::windows) struct Output {
    pub key: DisplayKey,
    // Used only to distinguish an updated Windows monitor item. Native owners
    // always re-resolve the actual HMONITOR before creating a capture item.
    pub identity: usize,
    pub adapter: AdapterId,
    pub bounds: PhysicalRect,
    pub dpi_x: Option<NonZeroU32>,
    pub dpi_y: Option<NonZeroU32>,
    pub refresh: Option<(u32, NonZeroU32)>,
    pub rotation: i32,
    pub primary: bool,
    pub hdr: bool,
    pub sdr_white: Option<NonZeroU32>,
    pub unavailable: BTreeMap<crate::package::metadata::DisplayField, Option<i32>>,
}

impl Output {
    pub fn from_native(monitor: &Monitor) -> Result<Self, ProbeError> {
        let adapter = stage(unsafe { monitor.adapter.GetDesc1() }, "Identify the monitor's display adapter")?.AdapterLuid;
        Ok(Self {
            key: monitor.key.clone(), identity: monitor.handle.0 as usize, adapter: adapter.into(),
            bounds: monitor.bounds, dpi_x: monitor.dpi_x, dpi_y: monitor.dpi_y, refresh: monitor.refresh,
            rotation: monitor.rotation, primary: monitor.primary, hdr: monitor.hdr, sdr_white: monitor.sdr_white,
            unavailable: monitor.unavailable.clone(),
        })
    }

    /// The same Windows monitor item on the same adapter: its capture item
    /// and device carry over.
    pub fn same_item(&self, other: &Self) -> bool {
        self.identity == other.identity && self.adapter == other.adapter
    }
}

pub(in crate::platform::windows) struct Snapshot {
    pub received: QpcTick,
    /// Every active output; none when the enumeration failed or left an
    /// output unreadable, so the list proves nothing.
    pub outputs: Option<Vec<Output>>,
    /// The readable outputs of an enumeration that left some unreadable.
    partial: Vec<Output>,
    /// Outputs identified but not read: their presence is unknown.
    unreadable: Vec<DisplayKey>,
}

impl Snapshot {
    fn new(received: QpcTick, survey: Result<Survey, ProbeError>) -> Self {
        let Ok(survey) = survey else {
            return Self { received, outputs: None, partial: Vec::new(), unreadable: Vec::new() };
        };
        let mut unreadable: Vec<_> = survey.unreadable.into_iter().map(|(key, _)| key).collect();
        let mut outputs = Vec::with_capacity(survey.monitors.len());
        for monitor in &survey.monitors {
            match Output::from_native(monitor) {
                Ok(output) => outputs.push(output),
                Err(_) => unreadable.push(monitor.key.clone()),
            }
        }
        if unreadable.is_empty() {
            Self { received, outputs: Some(outputs), partial: Vec::new(), unreadable }
        } else {
            Self { received, outputs: None, partial: outputs, unreadable }
        }
    }

    /// The output of `key`: `Some(None)` proves it absent, `None` proves
    /// nothing. Another output's unreadable properties do not affect it (V4).
    pub fn output(&self, key: &DisplayKey) -> Option<Option<&Output>> {
        let outputs = match &self.outputs {
            Some(outputs) => outputs,
            None if self.unreadable.is_empty() || self.unreadable.contains(key) => return None,
            None => &self.partial,
        };
        Some(outputs.iter().find(|output| output.key == *key))
    }
}

#[derive(Clone)]
pub(in crate::platform::windows) enum Route {
    Active(MonitorCapture),
    Reconfiguring(GeometryId),
    Missing(GeometryId),
}

impl Route {
    pub fn capture(&self) -> Option<&MonitorCapture> {
        match self { Self::Active(capture) => Some(capture), _ => None }
    }
}

use super::super::pipeline::{Notify, Wake, channel};

struct LatestSurvey {
    input: channel::Receiver<Arc<Snapshot>>,
    current: Option<Arc<Snapshot>>,
}

impl LatestSurvey {
    fn read(&mut self) -> Option<Arc<Snapshot>> {
        if let Ok(snapshot) = self.input.try_recv() { self.current = Some(snapshot); }
        self.current.clone()
    }
}

pub(in crate::platform::windows) struct SurveyOwner {
    capture: channel::Sender<Arc<Snapshot>>,
    context: channel::Sender<Arc<Snapshot>>,
    notify: Notify,
}

pub(in crate::platform::windows) struct Topology {
    survey: RefCell<LatestSurvey>,
    routes: BTreeMap<MonitorId, RouteOutputs>,
}

pub(in crate::platform::windows) struct BufferTopology {
    survey: RefCell<LatestSurvey>,
    routes: RefCell<BTreeMap<MonitorId, channel::Receiver<Route>>>,
    selected: RefCell<SelectedGeometry>,
}

struct RouteOutputs {
    context: channel::Sender<Route>,
    selected: channel::Sender<Option<GeometryId>>,
}

struct SelectedGeometry {
    inputs: BTreeMap<MonitorId, channel::Receiver<Option<GeometryId>>>,
    current: BTreeMap<MonitorId, Option<GeometryId>>,
    revision: u64,
}

impl SurveyOwner {
    pub fn connect(monitors: impl Iterator<Item = MonitorId>, notify: Notify, buffer: Arc<Wake>) -> (Self, Topology, BufferTopology) {
        let (capture, capture_input) = channel::channel_with_capacity(Default::default(), 1);
        let (context, context_input) = channel::channel_with_capacity(buffer.clone(), 1);
        let mut routes = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        let mut selected_inputs = BTreeMap::new();
        for monitor in monitors {
            let (send, receive) = channel::channel(buffer.clone());
            let (selected, latest) = channel::channel_with_capacity(buffer.clone(), 1);
            routes.insert(monitor, RouteOutputs { context: send, selected });
            selected_inputs.insert(monitor, latest);
            inputs.insert(monitor, receive);
        }
        let view = |input| RefCell::new(LatestSurvey { input, current: None });
        (Self { capture, context, notify }, Topology { survey: view(capture_input), routes },
            BufferTopology { survey: view(context_input), routes: RefCell::new(inputs),
                selected: RefCell::new(SelectedGeometry { inputs: selected_inputs, current: BTreeMap::new(), revision: 0 }) })
    }

    pub fn refresh(&self) {
        let Ok(received) = clock::qpc() else { return };
        let snapshot = Arc::new(Snapshot::new(received, survey()));
        self.capture.send(snapshot.clone());
        self.context.send(snapshot);
        self.notify.publish(super::super::pipeline::Event::Topology);
    }
}

impl Topology {
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> { self.survey.borrow_mut().read() }

    pub fn capture(&self, capture: MonitorCapture) { self.set_route(capture.geometry.id.monitor, Route::Active(capture)); }
    pub fn missing(&self, geometry: GeometryId) { self.set_route(geometry.monitor, Route::Missing(geometry)); }
    pub fn reconfiguring(&self, geometry: GeometryId) { self.set_route(geometry.monitor, Route::Reconfiguring(geometry)); }

    fn set_route(&self, monitor: MonitorId, route: Route) {
        if let Some(output) = self.routes.get(&monitor) {
            output.selected.send(route.capture().map(|capture| capture.geometry.id));
            output.context.send(route);
        }
    }
}

impl BufferTopology {
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> { self.survey.borrow_mut().read() }

    pub fn revision(&self) -> u64 {
        let mut selected = self.selected.borrow_mut();
        let SelectedGeometry { inputs, current, revision } = &mut *selected;
        for (monitor, input) in inputs {
            if let Ok(update) = input.try_recv() {
                current.insert(*monitor, update);
                *revision = revision.wrapping_add(1);
            }
        }
        *revision
    }

    pub fn drain_routes(&self, mut receive: impl FnMut(MonitorId, Route)) {
        for (monitor, input) in self.routes.borrow_mut().iter_mut() {
            for _ in 0..channel::CAPACITY {
                let Ok(route) = input.try_recv() else { break };
                receive(*monitor, route);
            }
        }
    }

    pub fn geometry(&self, monitor: MonitorId) -> Option<GeometryId> {
        self.selected.borrow().current.get(&monitor).copied().flatten()
    }
}
