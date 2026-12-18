//! Serial staging-read microbenchmark. The production capture loop is unchanged.
use super::{Dispatcher, Duration, Event, Instant, Interface, Notify, Owner, ProbeGuard, Reason, Wait};
use crate::platform::windows::{com_apartment, event_api_tests::device, gpu_completion as gpu, pixels};
use std::rc::Rc;
use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM,
}};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case { T1, T2, T3, T4, T5, T6, T7, T8 }
const CASES: [Case; 8] = [Case::T1, Case::T2, Case::T3, Case::T4, Case::T5, Case::T6, Case::T7, Case::T8];
const BLOCK: usize = 16;
const N: usize = BLOCK * CASES.len();

#[derive(Default)]
struct Stats {
    first_ok: usize, second_ok: usize, busy: usize, rearmed: usize, fallback_frames: usize,
    query_pending: usize, max_attempts: usize,
    prepare: Vec<u128>, submit: Vec<u128>, retire: Vec<u128>, retry_cycle: Vec<u128>,
    first: Vec<u128>, second: Vec<u128>, later: Vec<u128>, between: Vec<u128>,
    to_ready: Vec<u128>, ready_to_map: Vec<u128>, total: Vec<u128>,
}

fn summary(values: &mut [u128]) -> Value {
    if values.is_empty() { return Value::Null; }
    values.sort_unstable();
    let n = values.len();
    let rank = |p: usize| values[(p * n).div_ceil(100) - 1];
    json!({"n":n,"p50":rank(50),"p95":rank(95),"p99":rank(99),"max":values[n-1]})
}

impl Stats {
    fn report(&mut self, case: Case, layout: &str) {
        assert_eq!(self.total.len(), N);
        assert_eq!(self.first.len(), N);
        assert_eq!(self.first_ok + self.second.len(), N);
        assert_eq!(self.busy, self.second.len() + self.later.len());
        assert_eq!(self.prepare.len(), N + self.rearmed);
        assert_eq!(self.rearmed, self.retry_cycle.len());
        assert_eq!(self.rearmed + self.between.len(), self.busy + self.query_pending);
        if matches!(case, Case::T2 | Case::T3 | Case::T4) {
            assert_eq!(self.first_ok + self.second_ok + self.fallback_frames, N);
        }
        assert_eq!(self.prepare.len(), self.submit.len());
        assert_eq!(self.prepare.len(), self.retire.len());
        if case == Case::T7 { assert_eq!(self.first_ok, N); }
        println!("PERF_GPU_MAP {}", json!({
            "case":format!("{case:?}"), "layout":layout, "verified":self.total.len(),
            "first_ok":self.first_ok, "second_ok":self.second_ok, "busy":self.busy,
            "max_attempts":self.max_attempts, "rearmed":self.rearmed,
            "fallback_frames":self.fallback_frames, "query_pending":self.query_pending,
            "prepare_ns":summary(&mut self.prepare), "submit_ns":summary(&mut self.submit),
            "retire_ns":summary(&mut self.retire), "retry_cycle_ns":summary(&mut self.retry_cycle),
            "map1_ns":summary(&mut self.first), "map2_ns":summary(&mut self.second),
            "later_ns":summary(&mut self.later), "between_ns":summary(&mut self.between),
            "to_ready_ns":summary(&mut self.to_ready), "ready_to_map_ns":summary(&mut self.ready_to_map),
            "total_ns":summary(&mut self.total)
        }));
    }
}

struct Bench {
    device: ID3D11Device, context: ID3D11DeviceContext, context3: ID3D11DeviceContext3,
    route: Owner, notify: Notify, events: Rc<gpu::Owner>, kind: gpu::Kind,
    shared: ID3D11Fence, value: u64, query: ID3D11Query,
    target: ID3D11Texture2D, row_bytes: usize, height: usize,
}

impl Bench {
    // All fence paths use the production callback, readiness check and retirement.
    fn signal(&mut self, source: Option<&ID3D11Texture2D>, case: Case, s: &mut Stats, deadline: Instant) {
        let start = Instant::now();
        let prepared = if case == Case::T8 {
            self.value += 1;
            self.events.fixture_reuse(self.kind, &self.shared, self.value).unwrap_or_else(|e| panic!("{e}"))
        } else {
            self.events.prepare(&self.device, self.kind).unwrap_or_else(|e| panic!("{e}")).unwrap()
        };
        s.prepare.push(start.elapsed().as_nanos());
        if let Some(src) = source {
            unsafe {
                self.context.CopyResource(&self.target, src);
                if case == Case::T6 { self.context.End(&self.query); }
            }
        }
        let mut guard = ProbeGuard(true);
        let begin = Instant::now();
        let ticket = prepared.submit(&self.context).unwrap_or_else(|e| panic!("{e}"));
        s.submit.push(begin.elapsed().as_nanos());
        loop {
            assert!(Instant::now() < deadline, "completion timeout {case:?}");
            self.route.service();
            let begin = Instant::now();
            self.events.service().unwrap_or_else(|e| panic!("{e}"));
            if ticket.ready() {
                s.retire.push(begin.elapsed().as_nanos());
                break;
            }
            self.route.wait(Some(deadline));
        }
        guard.0 = false;
        assert!(!self.events.has_pending());
        if source.is_none() {
            s.rearmed += 1;
            s.retry_cycle.push(start.elapsed().as_nanos());
        }
    }

    fn flush_event(&self, src: &ID3D11Texture2D, s: &mut Stats, deadline: Instant) {
        let start = Instant::now();
        let event = Event::new();
        let wait = Wait::new(&event, 1, self.notify.clone(), None);
        s.prepare.push(start.elapsed().as_nanos());
        let mut guard = ProbeGuard(true);
        unsafe { self.context.CopyResource(&self.target, src); }
        let begin = Instant::now();
        unsafe { self.context3.Flush1(D3D11_CONTEXT_TYPE_ALL, Some(event.handle())); }
        wait.arm();
        s.submit.push(begin.elapsed().as_nanos());
        self.route.wait_reasons(Reason::Video as u32, deadline).expect("Flush1 notification timeout");
        let begin = Instant::now();
        wait.received(1);
        event.wait();
        guard.0 = false;
        drop(wait);
        drop(event);
        s.retire.push(begin.elapsed().as_nanos());
    }

    fn query_done(&self) -> bool {
        // Keep S_FALSE distinct from S_OK, as in E1.
        let mut done = 0i32;
        let hr = unsafe { (self.context.vtable().GetData)(self.context.as_raw(), self.query.as_raw(),
            (&mut done as *mut i32).cast(), 4, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32) };
        if hr.0 == 1 { return false; }
        assert_eq!(hr.0, 0, "GetData failed {hr:?}");
        assert_ne!(done, 0);
        true
    }

    fn sample(&mut self, case: Case, src: &ID3D11Texture2D, expected: &[u8], previous: &[u8], s: &mut Stats) {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(5);
        if case == Case::T5 { self.flush_event(src, s, deadline); }
        else { self.signal(Some(src), case, s, deadline); }
        let ready = Instant::now();
        s.to_ready.push(ready.duration_since(started).as_nanos());
        if case == Case::T6 {
            while !self.query_done() {
                s.query_pending += 1;
                self.signal(None, case, s, deadline);
            }
        }
        let mut attempt = 0;
        let mut fallback = false;
        loop {
            assert!(Instant::now() < deadline, "readback timeout {case:?}");
            attempt += 1;
            let (ns, result) = pixels::fixture_read_map(&self.context, &self.target,
                self.row_bytes, self.height, case == Case::T7);
            let observed = Instant::now();
            match attempt {
                1 => s.first.push(ns),
                2 => s.second.push(ns),
                _ => s.later.push(ns),
            }
            if let Some((guard, rows)) = result {
                assert!(observed < deadline, "Map exceeded its deadline");
                s.first_ok += usize::from(attempt == 1);
                s.second_ok += usize::from(attempt == 2);
                s.max_attempts = s.max_attempts.max(attempt);
                s.ready_to_map.push(observed.duration_since(ready).as_nanos());
                s.total.push(observed.duration_since(started).as_nanos());
                // Validate every active byte outside the measured interval.
                let mut offset = 0;
                unsafe { rows.into_copy_chunks().for_each(|bytes| {
                    assert!(bytes == &expected[offset..offset+bytes.len()], "pixel mismatch {case:?}");
                    offset += bytes.len();
                }); }
                drop(guard);
                assert_eq!(offset, expected.len());
                break;
            }
            s.busy += 1;
            if attempt == 1 && matches!(case, Case::T2 | Case::T3 | Case::T4) {
                let begin = Instant::now();
                match case {
                    Case::T3 => {
                        self.route.service();
                        self.events.service().unwrap_or_else(|e| panic!("{e}"));
                        // Fixed CPU work comparable to one luma difference pass.
                        let diff: u32 = expected.iter().zip(previous).take(256 * 144)
                            .map(|(a,b)| u32::from(a.abs_diff(*b))).sum();
                        std::hint::black_box(diff);
                    }
                    Case::T4 => unsafe { self.context.Flush(); },
                    _ => {}
                }
                s.between.push(begin.elapsed().as_nanos());
                continue;
            }
            if !fallback { s.fallback_frames += 1; fallback = true; }
            self.signal(None, case, s, deadline);
        }
    }
}

#[test]
#[ignore = "Isolated Windows D3D11 staging comparison including blocking Map in T7"]
fn gpu_map_comparison() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    for (layout, width, height, format, bpp, kind) in [
        ("thumb", 256u32, 144u32, DXGI_FORMAT_R8_UNORM, 1usize, gpu::Kind::Thumbnail),
        ("bgra4k", 3840, 2160, DXGI_FORMAT_B8G8R8A8_UNORM, 4, gpu::Kind::Still),
    ] {
        println!("PERF_GPU_MAP_BEGIN layout={layout}");
        let id = crate::protocol::MonitorId(1);
        let dispatcher = Dispatcher::start([id].into_iter()).unwrap();
        let notify = dispatcher.pipeline.notifier();
        let route = dispatcher.pipeline.register(id).unwrap();
        let device = device();
        let context = unsafe { device.GetImmediateContext().unwrap() };
        let context3 = context.cast::<ID3D11DeviceContext3>().unwrap();
        let device5 = device.cast::<ID3D11Device5>().unwrap();
        let mut shared: Option<ID3D11Fence> = None;
        let mut query: Option<ID3D11Query> = None;
        unsafe {
            device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut shared).unwrap();
            device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query)).unwrap();
        }
        let row_bytes = width as usize * bpp;
        let make = |staging| pixels::texture(&device, width, height, format, 0, staging).unwrap_or_else(|e| panic!("{e}"));
        let target = make(true);
        let sources = [0u8, 131].map(|seed| {
            let bytes: Vec<u8> = (0..row_bytes * height as usize)
                .map(|i| ((i.wrapping_mul(47) % 251) as u8).wrapping_add(seed)).collect();
            let src = make(false);
            unsafe { context.UpdateSubresource(&src, 0, None, bytes.as_ptr().cast(), row_bytes as u32, 0); }
            (src, bytes)
        });
        let events = gpu::Owner::new(notify.clone());
        events.fixture_measure();
        let mut bench = Bench { device, context, context3, route, notify, events, kind,
            shared:shared.unwrap(), value:0, query:query.unwrap(), target, row_bytes, height:height as usize };
        let mut stats: [Stats; 8] = std::array::from_fn(|_| Stats::default());
        let mut seq = 0usize;
        // Warm all paths, then rotate the first case each round to balance order.
        for round in 0..=CASES.len() {
            for j in 0..CASES.len() {
                let i = (j + round) % CASES.len();
                let mut warm = Stats::default();
                let s = if round == 0 { &mut warm } else { &mut stats[i] };
                let samples = if round == 0 { 4 } else { BLOCK };
                for _ in 0..samples {
                    let (src, bytes) = &sources[seq % 2];
                    bench.sample(CASES[i], src, bytes, &sources[1 - seq % 2].1, s);
                    seq += 1;
                }
            }
        }
        for (case, row) in CASES.into_iter().zip(&mut stats) { row.report(case, layout); }
        assert!(!bench.events.has_pending());
        drop(bench.events.fixture_take());
    }
}
