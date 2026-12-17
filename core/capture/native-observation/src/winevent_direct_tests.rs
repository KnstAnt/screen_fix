//! No hooks installed. Direct uses all three production drain implementations.
//! Synthetic producers publish through the same bounded queues as callbacks.
use super::*;
use std::{hint::black_box, time::{Duration, Instant}};

#[derive(Debug, Copy, Clone, PartialEq)]
enum Route { Foreground, Enrichment, Elevated }
#[derive(Debug, Copy, Clone, PartialEq)]
enum Mode { Baseline, Direct }
use Mode::*;
use Route::*;
const ROUTES: [Route; 3] = [Foreground, Enrichment, Elevated];

fn notice(id: u64) -> Notice {
    Notice {
        event: match id % 4 {
            0 => EVENT_SYSTEM_FOREGROUND, 1 => EVENT_OBJECT_FOCUS,
            2 => EVENT_OBJECT_LOCATIONCHANGE, _ => EVENT_SYSTEM_DESKTOPSWITCH,
        },
        window: WindowId(id), thread: 7, source_tick: Some(MessageTickMs(42)),
        receipt: QpcTick(100), ..EMPTY
    }
}

struct Paths {
    fg: ForegroundInbox,
    context: BufferContext,
    elevated: Notifications,
}

impl Paths {
    fn new() -> Self {
        let queue = || Arc::new(ConcurrentQueue::bounded(QUEUE_LENGTH));
        let fg = ForegroundInbox(Arc::new(ForegroundReceipts {
            notices: queue(), lost: Default::default(), alive: AtomicBool::new(true),
        }), Default::default());
        let context = BufferContext {
            hooks: None, pending: ContextRing(Box::new(UnsafeCell::new(Pending::new()))),
            notices: queue(), lost: Default::default(),
            location_losses: fifo::channel_with_capacity(Default::default(), 1).1,
            stop: Default::default(), locations: std::thread::spawn(|| ()),
            stop_wake: Arc::new(WakeEvent::new(false).unwrap()),
        };
        let elevated = Notifications {
            stop: Default::default(), lost: Default::default(), main: None, locations: None,
            threads: [0;2], progress: Arc::new([AtomicI64::new(100), AtomicI64::new(101)]),
            notices: queue(),
        };
        Self { fg, context, elevated }
    }

    fn queue(&self, route: Route) -> &Arc<ConcurrentQueue<Notice>> {
        match route {
            Foreground => &self.fg.0.notices,
            Enrichment => &self.context.notices,
            Elevated => &self.elevated.notices,
        }
    }

    fn read(&self, route: Route, mode: Mode, visit: impl FnMut(Notice)) {
        if mode == Direct {
            match route {
                Foreground => self.fg.drain().for_each(visit),
                Enrichment => self.context.drain().for_each(visit),
                Elevated => self.elevated.drain().for_each(visit),
            }
            return;
        }
        // Previous eager implementations, retained only for comparison.
        let q = self.queue(route);
        if route == Foreground {
            let batch: Vec<_> = std::iter::from_fn(|| q.pop().ok()).take(QUEUE_LENGTH).collect();
            batch.into_iter().for_each(visit);
        } else {
            if route == Enrichment {
                let b = &self.context;
                flush_pending(&b.pending.0, &b.notices, &|span| b.lost.note(span), None);
            }
            let batch: [Option<Notice>; QUEUE_LENGTH] = std::array::from_fn(|_| q.pop().ok());
            batch.into_iter().flatten().for_each(visit);
        }
    }

    fn all(&self, route: Route, mode: Mode) -> Vec<Notice> {
        let mut rows = Vec::new();
        self.read(route, mode, |n| rows.push(n));
        rows
    }
}

fn offer(q: &ConcurrentQueue<Notice>, first: u64, count: u64) -> Vec<Notice> {
    (first..first+count).filter_map(|id| q.force_push(notice(id)).unwrap()).collect()
}

#[test]
fn r17_winevent_direct_order_equal_ticks_and_overflow() {
    let paths = Paths::new();
    for route in ROUTES {
        for count in [0u64,1,9,10,11,13,35] {
            for mode in [Baseline, Direct] {
                let evicted = offer(paths.queue(route), 1, count);
                let mut expected: Vec<_> = (1..=count).map(notice).collect();
                let tail = expected.split_off(count.saturating_sub(QUEUE_LENGTH as u64) as usize);
                assert_eq!(evicted, expected);
                assert_eq!(paths.all(route,mode), tail);
                assert!(paths.all(route,mode).is_empty());
            }
        }
    }
}

#[test]
fn r17_winevent_direct_concurrent_delivery() {
    let paths = Paths::new();
    for route in ROUTES {
        for (initial, arriving) in [(1u64,3u64),(6,4),(10,1),(10,4),(10,13)] {
            for mode in [Baseline, Direct] {
                let q = paths.queue(route);
                assert!(offer(q,1,initial).is_empty());
                let mut rows = Vec::new();
                let mut lost = Vec::new();
                // Force the producer to complete between the first and second
                // handler calls. No scheduler-dependent oracle or timing threshold.
                paths.read(route,mode,|n| {
                    rows.push(n);
                    if rows.len() == 1 {
                        let queue = Arc::clone(q);
                        lost = std::thread::spawn(move || offer(&queue,initial+1,arriving)).join().unwrap();
                    }
                });
                let first = rows.len();
                let tail = paths.all(route, mode);
                let second = tail.len();
                assert!(first <= QUEUE_LENGTH && second <= QUEUE_LENGTH);
                rows.extend(tail);
                assert!(q.is_empty());
                let consumed = if mode == Baseline { initial } else { 1 };
                let displaced = (initial-consumed+arriving).saturating_sub(QUEUE_LENGTH as u64);
                let expected_lost: Vec<_> = (consumed+1..consumed+1+displaced).map(notice).collect();
                assert_eq!(lost, expected_lost);
                let expected: Vec<_> = (1..=initial+arriving)
                    .filter(|&id| id <= consumed || id > consumed+displaced).map(notice).collect();
                assert_eq!(rows, expected);
                let expected_first = if mode == Baseline { initial as usize } else { expected.len().min(QUEUE_LENGTH) };
                assert_eq!(first, expected_first);
                eprintln!("PERF_LAST phase=we_concurrent route={route:?} mode={mode:?} initial={initial} arriving={arriving} first={first} second={second} evicted={:?}",
                    lost.iter().map(|n| n.window.0).collect::<Vec<_>>());
            }
        }
    }
}

#[test]
fn r17_winevent_direct_elevated_progress_and_stop() {
    for mode in [Baseline,Direct] {
        let mut p = Paths::new();
        let q = Arc::clone(p.queue(Elevated));
        let ready = p.elevated.before_qpc();
        assert_eq!(ready,QpcTick(100));
        for id in 1..=3 {
            q.force_push(Notice { receipt: QpcTick(96+id as i64), ..notice(id) }).unwrap();
        }
        let mut first = Vec::new();
        p.read(Elevated,mode,|n| {
            first.push(n);
            if first.len() == 1 {
                q.force_push(Notice { receipt: QpcTick(101), ..notice(4) }).unwrap();
            }
        });
        assert_eq!(first.iter().filter(|n| n.receipt < ready).count(),3);
        assert_eq!(p.elevated.before_qpc(),ready);
        // A producer can publish its accepted tail after Stop was requested.
        let stop = p.elevated.stop.clone();
        p.elevated.main = Some(std::thread::spawn(move || {
            while !stop.load(Acquire) { std::thread::yield_now(); }
            q.force_push(Notice { receipt: QpcTick(102), ..notice(5) }).unwrap();
        }));
        assert!(p.elevated.stop_producers());
        let tail = p.all(Elevated,mode);
        eprintln!("PERF_LAST phase=we_elevated_stop mode={mode:?} first={} final={} ready={}",first.len(),tail.len(),ready.0);
        first.extend(tail);
        assert_eq!(first.iter().map(|n| n.window.0).collect::<Vec<_>>(),[1,2,3,4,5]);
        assert!(p.all(Elevated,mode).is_empty());
    }
}

#[test]
fn r17_winevent_direct_ring_tail_and_loss() {
    for mode in [Baseline,Direct] {
        let mut p = Paths::new();
        let ring = p.context.pending.0.get_mut();
        for id in 1..=RING_LENGTH+3 { ring.push(notice(id as u64)); }
        let rows = p.all(Enrichment,mode);
        assert_eq!(rows, (RING_LENGTH+4-QUEUE_LENGTH..=RING_LENGTH+3)
            .map(|id| notice(id as u64)).collect::<Vec<_>>());
        assert_eq!(p.context.take_loss().unwrap().count,3);
        assert!(p.context.take_loss().is_none());
        assert!(p.all(Enrichment,mode).is_empty());
    }
}

fn stats(mut ns: Vec<u128>) -> String {
    if ns.is_empty() { return "none".into(); }
    ns.sort_unstable();
    let rank = |p:usize| ns[(ns.len()*p).div_ceil(100)-1];
    format!("{}/{}/{}",rank(50),rank(95),rank(100))
}

#[test]
fn r17_winevent_direct_latency() {
    let p = Paths::new();
    // Time only the drain and consumer, with equal callback work. Report
    // first and complete delivery separately; exclude producer setup.
    for route in ROUTES {
        for count in [0u64,1,10] {
            for (run,mode) in [Baseline,Direct,Direct,Baseline].into_iter().enumerate() {
                let mut first = Vec::new();
                let mut total = Vec::new();
                for i in 0..2100 {
                    assert!(offer(p.queue(route),1,count).is_empty());
                    let mut received = 0;
                    let mut head = Duration::ZERO;
                    let start = Instant::now();
                    p.read(route,mode,|n| {
                        if received == 0 { head = start.elapsed(); }
                        black_box(n);
                        received += 1;
                    });
                    let elapsed = start.elapsed();
                    assert_eq!(received,count);
                    if i >= 100 {
                        if count > 0 { first.push(head.as_nanos()); }
                        total.push(elapsed.as_nanos());
                    }
                }
                eprintln!("PERF_LAST phase=we_latency route={route:?} mode={mode:?} run={run} count={count} n=2000 ns=p50/p95/max first={} total={}",stats(first),stats(total));
            }
        }
    }
}

#[test]
fn r17_winevent_direct_concurrent_handler_latency() {
    // Publish during handler work, after the current snapshot was detached.
    // Report first-pass delivery and latency without declaring a time SLA.
    let p = Paths::new();
    for route in ROUTES {
        for mode in [Baseline, Direct] {
            let mut first_pass = 0;
            let mut elapsed = Vec::new();
            for _ in 0..12 {
                let queue = Arc::clone(p.queue(route));
                assert!(offer(&queue,1,1).is_empty());
                let (trigger, start) = std::sync::mpsc::sync_channel::<()>(0);
                let worker = std::thread::spawn(move || {
                    start.recv().unwrap();
                    let at = Instant::now();
                    queue.force_push(notice(2)).unwrap();
                    at
                });
                let mut delivered = None;
                p.read(route, mode, |n| {
                    if n.window.0 == 1 {
                        trigger.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(2));
                    } else {
                        assert_eq!(n,notice(2));
                        delivered = Some(Instant::now());
                        first_pass += 1;
                    }
                });
                let at = worker.join().unwrap();
                // No artificial inter-pass delay: measure the immediate next poll.
                p.read(route,mode,|n| {
                    assert_eq!(n,notice(2));
                    assert!(delivered.replace(Instant::now()).is_none());
                });
                elapsed.push(delivered.unwrap().duration_since(at).as_nanos());
                assert!(p.queue(route).is_empty());
            }
            eprintln!("PERF_LAST phase=we_handler route={route:?} mode={mode:?} n=12 first_pass={first_pass} producer_to_handler_ns_p50_p95_max={}",stats(elapsed));
            if mode == Baseline { assert_eq!(first_pass,0); }
        }
    }
}

#[test]
fn r17_winevent_direct_elevated_reopen_floor() {
    // Synthetic grant floors, following notices::poll's strict receipt > floor.
    // No real process queries or focus authorization in this transport test.
    let p = Paths::new();
    for mode in [Baseline, Direct] {
        let q = p.queue(Elevated);
        let mut accepted = Vec::new();
        for (floor, events) in [
            (Some(9), vec![(1,9),(2,10)]),
            (None, vec![(3,14),(4,18)]),
            (Some(20), vec![(5,19),(6,20),(7,21),(8,21)]),
        ] {
            for (id,at) in events {
                q.push(Notice { receipt: QpcTick(at), ..notice(id) }).unwrap();
            }
            p.read(Elevated,mode,|n| {
                if floor.is_some_and(|start| n.receipt.0 > start) { accepted.push(n.window.0); }
            });
            assert!(q.is_empty());
        }
        assert_eq!(accepted,[2,7,8]);
        eprintln!("PERF_LAST phase=we_grant mode={mode:?} accepted={accepted:?}");
    }
}

#[test]
fn r17_winevent_direct_partial_pass_preserves_tail() {
    let paths = Paths::new();
    for route in ROUTES {
        let q = paths.queue(route);
        assert!(offer(q, 1, 3).is_empty());
        let first = match route {
            Foreground => paths.fg.drain().next(),
            Enrichment => paths.context.drain().next(),
            Elevated => paths.elevated.drain().next(),
        };
        assert_eq!(first, Some(notice(1)));
        assert_eq!(q.len(), 2);
        assert_eq!(paths.all(route, Direct), [notice(2), notice(3)]);
    }
}
