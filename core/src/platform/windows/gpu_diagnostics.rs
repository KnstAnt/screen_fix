//! Optional, bounded GPU timestamp profiling on the capture owner's immediate
//! context. Never waits, flushes, maps, or changes the recording's error path.
use std::{cell::RefCell, collections::{BTreeMap, VecDeque}, time::{Duration, Instant}};
use windows::{core::Interface, Win32::Graphics::Direct3D11::*};
use crate::devlog::devlog;

const LIMIT: usize = 96;
thread_local! { static PROFILER: RefCell<Profiler> = RefCell::new(Profiler::new()); }

#[derive(Default)]
struct Metric { count: u64, total: u128, max: u128 }
impl Metric {
    fn add(&mut self, us: u128) { self.count += 1; self.total += us; self.max = self.max.max(us); }
}
struct Queries { disjoint: ID3D11Query, start: ID3D11Query, end: ID3D11Query }
impl Queries {
    fn new(context: &ID3D11DeviceContext) -> windows::core::Result<Self> {
        let device = unsafe { context.GetDevice()? };
        let query = |kind| -> windows::core::Result<ID3D11Query> {
            let mut value = None;
            unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 }, Some(&mut value))?; }
            value.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))
        };
        Ok(Self { disjoint: query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            start: query(D3D11_QUERY_TIMESTAMP)?, end: query(D3D11_QUERY_TIMESTAMP)? })
    }
}
struct Pending { queries: Queries, stage: &'static str, submitted: Instant, session_us: Option<i128>, polls: u64, last_poll: Instant, poll_gap_max_us: u128 }
#[derive(Clone, Copy)]
struct Sample { gpu_us: u128, observed_us: u128, session_us: Option<i128>, polls: u64, poll_gap_max_us: u128 }
// The matrix consumes one still and the head thumbnail in FIFO order.
// A busy Map keeps the same head until a successful Map completes its run.
#[cfg(test)]
#[derive(Default, serde::Serialize)]
pub(super) struct MapRetries {
    pub busy: u64,
    pub frames: u64,
    pub retried: u64,
    pub max_retries: u64,
    pub busy_pairs: u64,
    pending: u64,
}

#[cfg(test)]
#[derive(Default, serde::Serialize)]
pub(super) struct Fixture {
    pub skip_queries: bool,
    pub query_pairs: u64,
    pub still: MapRetries,
    pub thumbnail: MapRetries,
    pub nv12: MapRetries,
}

#[cfg(test)]
pub(super) fn fixture_begin(skip_queries: bool) {
    PROFILER.with(|cell| {
        let mut p = cell.borrow_mut();
        p.reset();
        p.fixture = Some(Fixture { skip_queries, ..Default::default() });
    });
}

#[cfg(test)]
pub(super) fn fixture_end() -> Fixture {
    PROFILER.with(|cell| cell.borrow_mut().fixture.take().expect("active GPU matrix"))
}

#[cfg(test)]
pub(super) fn fixture_map(stage: &str, busy: bool) {
    PROFILER.with(|cell| {
        let mut p = cell.borrow_mut();
        let Some(fixture) = p.fixture.as_mut() else { return; };
        let row = match stage {
            "thumbnail_map" => &mut fixture.thumbnail,
            "still_map" => &mut fixture.still,
            "video_map" => &mut fixture.nv12,
            _ => return,
        };
        if busy {
            row.busy += 1;
            row.pending += 1;
        } else {
            row.frames += 1;
            row.retried += u64::from(row.pending != 0);
            row.max_retries = row.max_retries.max(row.pending);
            row.busy_pairs += row.pending / 2;
            row.pending = 0;
        }
    });
}

struct Profiler {
    context: Option<ID3D11DeviceContext>, free: Vec<Queries>, pending: VecDeque<Pending>,
    metrics: BTreeMap<(&'static str, &'static str), Metric>, since: Instant,
    worst: BTreeMap<(&'static str, &'static str), Sample>,
    active: bool, disabled: bool,
    #[cfg(test)] fixture: Option<Fixture>,
}
impl Profiler {
    fn new() -> Self {
        Self { context: None, free: Vec::new(), pending: VecDeque::new(), metrics: BTreeMap::new(),
            since: Instant::now(), worst: BTreeMap::new(), active: false, disabled: false,
            #[cfg(test)] fixture: None }
    }
    fn record(&mut self, stage: &'static str, kind: &'static str, us: u128) {
        self.metrics.entry((stage, kind)).or_default().add(us);
    }
    fn flush(&mut self) {
        let window = self.since.elapsed().as_micros();
        use std::fmt::Write as _;
        let mut metrics = String::new();
        for ((stage, kind), value) in std::mem::take(&mut self.metrics) {
            let _ = write!(metrics, " stage={stage} kind={kind} count={} total_us={} max_us={};",
                value.count, value.total, value.max);
        }
        if !metrics.is_empty() { devlog!("gpu_detail", "window_us={window}{metrics}"); }
        let mut samples = String::new();
        for ((stage, criterion), sample) in std::mem::take(&mut self.worst) {
            let _ = write!(samples, " stage={stage} criterion={criterion} submitted_session_us={:?} gpu_interval_us={} submit_to_observed_us={} query_polls={} query_poll_gap_max_us={} observation_is_completion_upper_bound=true;",
                sample.session_us, sample.gpu_us, sample.observed_us, sample.polls, sample.poll_gap_max_us);
        }
        if !samples.is_empty() { devlog!("gpu_detail_sample", "window_us={window}{samples}"); }
        self.since = Instant::now();
    }
    fn poll(&mut self) {
        let poll_start = Instant::now();
        if let Some(context) = self.context.clone() {
            // Fixed upper bound. S_FALSE is pending, not a successful zero result.
            let count = self.pending.len();
            for _ in 0..count {
                let Some(mut item) = self.pending.pop_front() else { break };
                let observed = Instant::now();
                item.poll_gap_max_us = item.poll_gap_max_us.max(observed.duration_since(item.last_poll).as_micros());
                item.last_poll = observed;
                item.polls = item.polls.saturating_add(1);
                match result(&context, &item.queries) {
                    Ok(Some(us)) => {
                        self.record(item.stage, "gpu_interval", us);
                        let observed_us = item.submitted.elapsed().as_micros();
                        self.record(item.stage, "submit_to_observed", observed_us);
                        let sample = Sample { gpu_us: us, observed_us, session_us: item.session_us, polls: item.polls, poll_gap_max_us: item.poll_gap_max_us };
                        for (criterion, value) in [("gpu_max", us), ("observation_max", observed_us)] {
                            let best = self.worst.entry((item.stage, criterion)).or_insert(sample);
                            let old = if criterion == "gpu_max" { best.gpu_us } else { best.observed_us };
                            if value >= old { *best = sample; }
                        }
                        self.free.push(item.queries);
                    }
                    Ok(None) => self.pending.push_back(item),
                    Err(reason) => {
                        self.record(item.stage, reason, 0);
                        // A failed GetData does not prove that the GPU has
                        // released this query. Retire it, never recycle it.
                        if reason == "query_error" { self.disabled = true; }
                        else { self.free.push(item.queries); }
                    }
                }
            }
        }
        self.record("profiler_poll", "cpu_call", poll_start.elapsed().as_micros());
        if self.since.elapsed() >= Duration::from_secs(1) { self.flush(); }
    }
    fn reset(&mut self) {
        self.poll();
        while let Some(item) = self.pending.pop_front() { self.record(item.stage, "unresolved_at_reset", 0); }
        self.flush();
        self.free.clear(); self.context = None; self.disabled = false;
    }
}
impl Drop for Profiler { fn drop(&mut self) { self.reset(); } }

// Keep HRESULT: the generated Result<()> wrapper treats S_FALSE as Ok(()).
fn data<T: Default>(context: &ID3D11DeviceContext, query: &ID3D11Query) -> Result<Option<T>, &'static str> {
    let mut value = T::default();
    let hr = unsafe {
        (context.vtable().GetData)(context.as_raw(), query.as_raw(),
            (&mut value as *mut T).cast(), std::mem::size_of::<T>() as u32,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32)
    };
    match hr.0 { 0 => Ok(Some(value)), 1 => Ok(None), _ => Err("query_error") }
}
fn elapsed_us(start: u64, end: u64, frequency: u64, disjoint: bool) -> Result<u128, &'static str> {
    if disjoint || frequency == 0 || end < start { return Err("invalid_gpu_clock"); }
    Ok(u128::from(end - start) * 1_000_000 / u128::from(frequency))
}
fn result(context: &ID3D11DeviceContext, q: &Queries) -> Result<Option<u128>, &'static str> {
    let Some(clock) = data::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>(context, &q.disjoint)? else { return Ok(None) };
    if clock.Disjoint.as_bool() || clock.Frequency == 0 { return Err("invalid_gpu_clock"); }
    let Some(start) = data::<u64>(context, &q.start)? else { return Ok(None) };
    let Some(end) = data::<u64>(context, &q.end)? else { return Ok(None) };
    elapsed_us(start, end, clock.Frequency, false).map(Some)
}

/// One non-nested GPU scope. CPU time covers only the enclosed API calls;
/// query acquisition and polling occur before the CPU timer starts.
pub(super) struct Scope {
    context: ID3D11DeviceContext, queries: Option<Queries>, stage: &'static str, start: Instant,
    submitted: Instant, marker_us: u128, session_us: Option<i128>,
}
impl Scope {
    pub fn new(context: &ID3D11DeviceContext, stage: &'static str) -> Self {
        let preparation = Instant::now();
        let queries = PROFILER.with(|cell| {
            let mut p = cell.borrow_mut();
            #[cfg(test)]
            if p.fixture.as_ref().is_some_and(|f| f.skip_queries) { return None; }
            if p.active { p.record(stage, "nested_scope_skipped", 0); return None; }
            if p.context.as_ref().is_some_and(|old| old != context) { p.reset(); }
            p.context = Some(context.clone());
            p.poll();
            if p.disabled { p.record(stage, "gpu_unavailable", 0); return None; }
            let queries = if let Some(q) = p.free.pop() { Some(q) }
            else if p.pending.len() < LIMIT {
                match Queries::new(context) {
                    Ok(q) => Some(q),
                    Err(_) => { p.disabled = true; p.record(stage, "query_creation_failed", 0); None }
                }
            } else { p.record(stage, "query_capacity_skipped", 0); None };
            if queries.is_some() {
                p.active = true;
                #[cfg(test)]
                if let Some(f) = &mut p.fixture { f.query_pairs += 1; }
            }
            queries
        });
        PROFILER.with(|cell| cell.borrow_mut().record("profiler_prepare", "cpu_call", preparation.elapsed().as_micros()));
        let session_us = super::clock::qpc().ok().and_then(crate::devlog::session_us);
        let context = context.clone();
        let submitted = Instant::now();
        if let Some(q) = &queries { unsafe { context.Begin(&q.disjoint); context.End(&q.start); } }
        let marker_us = submitted.elapsed().as_micros();
        let start = Instant::now();
        Self { context, queries, stage, start, submitted, marker_us, session_us }
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        let cpu = self.start.elapsed().as_micros();
        let marker_start = Instant::now();
        if let Some(q) = &self.queries { unsafe { self.context.End(&q.end); self.context.End(&q.disjoint); } }
        let marker_us = self.marker_us + marker_start.elapsed().as_micros();
        PROFILER.with(|cell| {
            let mut p = cell.borrow_mut();
            p.record(self.stage, "cpu_call", cpu);
            p.record("profiler_markers", "cpu_call", marker_us);
            if let Some(queries) = self.queries.take() {
                p.active = false;
                p.pending.push_back(Pending { queries, stage: self.stage, submitted: self.submitted, session_us: self.session_us, polls: 0, last_poll: self.submitted, poll_gap_max_us: 0 });
            }
        });
    }
}
/// CPU-only work: Map, row packing, Flush, and comparison must not be mistaken
/// for GPU operation time. Call sites provide a closed, payload-free label.
pub(super) struct Cpu { stage: &'static str, start: Instant }
impl Cpu { pub fn new(stage: &'static str) -> Self { Self { stage, start: Instant::now() } } }
impl Drop for Cpu {
    fn drop(&mut self) {
        let us = self.start.elapsed().as_micros();
        PROFILER.with(|cell| cell.borrow_mut().record(self.stage, "cpu_call", us));
        #[cfg(test)]
        {
            use super::video_diagnostics::{fixture_sample, Stage};
            let stage = match self.stage {
                "completion_signal" => Stage::GpuSignal,
                "completion_register" => Stage::GpuRegister,
                "completion_flush" => Stage::GpuFlush,
                "completion_slot_release" => Stage::GpuSlotRelease,
                "e4_owner_map" => Stage::GpuMap,
                "e4_owner_rows" => Stage::GpuRows,
                "e4_owner_unmap" => Stage::GpuUnmap,
                _ => return,
            };
            fixture_sample(stage, us);
        }
    }
}
pub(super) fn record_wait(stage: &'static str, elapsed: Duration) {
    PROFILER.with(|cell| cell.borrow_mut().record(stage, "wait", elapsed.as_micros()));
    #[cfg(test)]
    {
        use super::video_diagnostics::{fixture_sample, Stage};
        match stage {
            "completion_event" => fixture_sample(Stage::GpuEventWait, elapsed.as_micros()),
            "completion_callback_drain" => fixture_sample(Stage::GpuCallbackDrain, elapsed.as_micros()),
            _ => {}
        }
    }
}
/// CPU download workers have no GPU queries and do not call capture poll().
pub(super) fn report_downloads(drained: bool) {
    PROFILER.with(|cell| {
        let mut profiler = cell.borrow_mut();
        if drained || profiler.since.elapsed() >= Duration::from_secs(1) { profiler.flush(); }
    });
}
pub(super) fn poll() { PROFILER.with(|cell| cell.borrow_mut().poll()); }
pub(super) struct Owner;
impl Drop for Owner { fn drop(&mut self) { PROFILER.with(|cell| cell.borrow_mut().reset()); } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gpu_clock_validation_and_scaling() {
        assert_eq!(elapsed_us(100, 350, 1_000_000, false), Ok(250));
        assert!(elapsed_us(10, 9, 1, false).is_err());
        assert!(elapsed_us(0, 9, 0, false).is_err());
        assert!(elapsed_us(0, 9, 1, true).is_err());
        assert!(elapsed_us(0, u64::MAX, 1, false).is_ok());
    }
    #[test]
    fn separate_cpu_gpu_and_incomplete_samples_in_log() {
        let log = crate::devlog::capture_fixture(|| {
            let mut p = Profiler::new();
            p.record("thumbnail_draw", "gpu_interval", 10);
            p.record("thumbnail_draw", "gpu_interval", 30);
            p.record("thumbnail_draw", "cpu_call", 7);
            p.record("thumbnail_draw", "invalid_gpu_clock", 0);
            p.worst.insert(("thumbnail_draw", "observation_max"), Sample {
                gpu_us: 30, observed_us: 74_000_000, session_us: None, polls: 1, poll_gap_max_us: 73_999_900 });
        });
        assert!(log.contains("kind=gpu_interval count=2 total_us=40 max_us=30"));
        assert!(log.contains("kind=cpu_call count=1 total_us=7 max_us=7"));
        assert!(log.contains("kind=invalid_gpu_clock count=1"));
        assert!(log.contains("gpu_interval_us=30 submit_to_observed_us=74000000 query_polls=1 query_poll_gap_max_us=73999900 observation_is_completion_upper_bound=true"));
    }
    #[test]
    #[ignore = "requires a Windows D3D11 hardware device; run manually"]
    fn hardware_timestamp_copy_smoke() {
        use windows::Win32::{Foundation::HMODULE, Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Dxgi::{IDXGIAdapter, Common::DXGI_FORMAT_B8G8R8A8_UNORM}}};
        let _apartment = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
        let mut device = None;
        unsafe {
            D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None).unwrap();
        }
        let device = device.unwrap();
        let context = unsafe { device.GetImmediateContext().unwrap() };
        let source = super::super::pixels::texture(&device, 1920, 1080, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false)
            .unwrap_or_else(|e| panic!("{e}"));
        let target = super::super::pixels::texture(&device, 1920, 1080, DXGI_FORMAT_B8G8R8A8_UNORM, 0, false)
            .unwrap_or_else(|e| panic!("{e}"));
        let log = crate::devlog::capture_fixture(|| {
            let _owner = Owner;
            for _ in 0..4 {
                let _scope = Scope::new(&context, "test_copy");
                unsafe { context.CopyResource(&target, &source); }
            }
            // Test-only submission/wait: the production profiler never does this.
            unsafe { context.Flush(); }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                poll();
                let done = PROFILER.with(|p| p.borrow().pending.is_empty());
                if done { break; }
                assert!(Instant::now() < deadline, "timestamp queries did not complete");
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        println!("{log}");
        let completed: u64 = log.split(';')
            .filter(|line| line.contains("stage=test_copy kind=gpu_interval "))
            .filter_map(|line| line.split_whitespace().find_map(|field| field.strip_prefix("count=")))
            .map(|count| count.parse::<u64>().unwrap()).sum();
        assert_eq!(completed, 4, "every copy needs one valid GPU interval");
        assert!(!log.contains("query_error"));
        assert!(!log.contains("invalid_gpu_clock"));
        assert!(!log.contains("unresolved_at_reset"));
    }

}
