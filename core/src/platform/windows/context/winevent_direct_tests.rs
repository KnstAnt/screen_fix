//! Synthetic receipt streams for Context. Production Pause, deferral and
//! timing helpers, without opening WinEvent hooks or observing real windows.
use super::*;
use concurrent_queue::ConcurrentQueue;
use crate::protocol::{AdmissionEpoch, QpcFrequency};
use screen_fix_native_observation::fifo::CAPACITY;
use std::num::NonZeroU64;

fn receipt(start: i64, at: i64) -> Receipt {
    Receipt {
        clock: ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) },
        boundary: crate::session::AdmissionBoundary { epoch: AdmissionEpoch(2), qpc: QpcTick(start), time: SessionTimeUs(start) },
        qpc: QpcTick(at), tick_anchor: None,
    }
}

fn event(id: u64, at: i64) -> Notice {
    Notice { window: WindowId(id), thread: 7, event: EVENT_SYSTEM_FOREGROUND,
        object: 0, receipt: QpcTick(at), timing: None, source_tick: None }
}

struct Feed {
    resumed: VecDeque<Notice>,
    future: VecDeque<Notice>,
    foreground: ConcurrentQueue<Notice>,
    enrichment: ConcurrentQueue<Notice>,
}

impl Feed {
    fn new() -> Self {
        Self { resumed: VecDeque::new(), future: VecDeque::new(),
            foreground: ConcurrentQueue::bounded(CAPACITY), enrichment: ConcurrentQueue::bounded(CAPACITY) }
    }

    fn pass(&mut self, direct: bool, mut visit: impl FnMut(Notice)) {
        let fg = &self.foreground;
        let extra = &self.enrichment;
        let resumed = self.resumed.drain(..);
        let foreground = std::iter::from_fn(|| fg.pop().ok()).take(CAPACITY);
        if direct {
            resumed.chain(foreground).chain(std::iter::from_fn(|| extra.pop().ok()).take(CAPACITY))
                .for_each(&mut visit);
        } else {
            let foreground: Vec<_> = foreground.collect();
            let batch: [Option<Notice>; CAPACITY] = std::array::from_fn(|_| extra.pop().ok());
            resumed.chain(foreground).chain(batch.into_iter().flatten()).for_each(&mut visit);
        }
    }

    fn read(&mut self, direct: bool, r: Receipt) -> Vec<Notice> {
        let deferred = std::mem::take(&mut self.future);
        let mut future = VecDeque::new();
        let mut rows = Vec::new();
        let mut classify = |n: Notice| {
            let n = pin_notice(n,r);
            if n.receipt > r.qpc { defer_notice(&mut future,n); }
            else if n.receipt >= r.boundary.qpc { rows.push(n); }
        };
        // Apply the same receipt cut to deferred and newly delivered events.
        deferred.into_iter().for_each(&mut classify);
        self.pass(direct, &mut classify);
        self.future = future;
        rows
    }
}

#[test]
fn r17_winevent_direct_pause_resume_stop() {
    let run = |direct| {
        let mut f = Feed::new();
        let mut suppressed = 0u64;
        for (i,at) in [9,10,19,20,20,31].into_iter().enumerate() {
            f.foreground.push(event(i as u64+1,at)).unwrap();
        }
        f.enrichment.push(Notice { event: EVENT_OBJECT_LOCATIONCHANGE, ..event(7,20) }).unwrap();
        let mut retained = VecDeque::new();
        f.pass(direct, |n| {
            if retain_after_pause(n.receipt,QpcTick(10),QpcTick(20),&mut suppressed) {
                defer_notice(&mut retained,n);
            }
        });
        assert_eq!(suppressed,2);
        std::mem::swap(&mut retained,&mut f.resumed);
        f.foreground.push(event(8,20)).unwrap();
        f.enrichment.push(Notice { event: EVENT_OBJECT_FOCUS, ..event(9,21) }).unwrap();
        let rows = f.read(direct,receipt(20,20));
        assert_eq!(rows.iter().map(|n| n.window.0).collect::<Vec<_>>(),[4,5,7,8]);
        assert_eq!(rows.iter().filter(|n| n.event==EVENT_SYSTEM_FOREGROUND)
            .max_by_key(|n| n.receipt).unwrap().window,WindowId(8));
        f.foreground.push(event(10,30)).unwrap();
        f.foreground.push(event(11,31)).unwrap();
        f.foreground.close();
        f.enrichment.close();
        let stop = f.read(direct,receipt(20,30));
        assert_eq!(stop.iter().map(|n| n.window.0).collect::<Vec<_>>(),[9,10]);
        assert_eq!(f.future.iter().map(|n| n.window.0).collect::<Vec<_>>(),[6,11]);
        assert!(f.read(direct,receipt(20,30)).is_empty());
        eprintln!("PERF_LAST phase=we_context direct={direct} suppressed={suppressed} resumed={} stop={} after_stop={}",rows.len(),stop.len(),f.future.len());
        (rows,stop,f.future)
    };
    assert_eq!(run(false),run(true));
}

#[test]
fn r17_winevent_direct_reversed_receipts_and_pinned_timing() {
    let run = |direct| {
        let mut f = Feed::new();
        let mut pinned = event(1,40);
        pinned.timing = Some(crate::protocol::ipc::elevated::WindowTiming {
            anchor: None, interval: Some((QpcTick(15),QpcTick(27))),
        });
        f.foreground.push(pinned).unwrap();
        f.foreground.push(event(2,30)).unwrap();
        f.enrichment.push(event(3,29)).unwrap();
        f.enrichment.push(event(4,9)).unwrap();
        let first = f.read(direct,receipt(10,30));
        assert_eq!(first.iter().map(|n| n.window.0).collect::<Vec<_>>(),[2,3]);
        f.foreground.push(event(5,40)).unwrap();
        let second = f.read(direct,receipt(10,40));
        assert_eq!(second[0],pinned);
        assert_eq!(second.iter().map(|n| n.window.0).collect::<Vec<_>>(),[1,5]);
        assert!(f.future.is_empty());
        (first,second)
    };
    assert_eq!(run(false),run(true));
}


#[test]
fn r17_id_only_ordinary_focus_cut_bounds() {
    let r = receipt(100, 200);
    let old = super::tests::visit(1, 1, 1, 110);
    let mut focus = event(1, 180);
    focus.event = EVENT_OBJECT_FOCUS;
    focus.thread = 1;
    focus.timing = Some(crate::protocol::ipc::elevated::WindowTiming {
        anchor: None, interval: Some((QpcTick(120), QpcTick(135))),
    });
    let cut = |notices: &[Notice], keys, end| ordinary_input_cut(r, old,
        Some(QpcTick(150)), QpcTick(end), notices, keys).unwrap();
    let timed = cut(&[focus], true, 200).unwrap();
    assert_eq!((timed.start.0, timed.end.0, timed.epoch.0, timed.keys_only), (120,200,2,true));
    let uia = cut(&[], true, 200).unwrap();
    assert_eq!((uia.start.0, uia.end.0), (150,200));
    assert!(cut(&[],true,150).is_none());
    let mut switched = focus;
    switched.event = EVENT_SYSTEM_FOREGROUND;
    switched.receipt = QpcTick(115);
    let all = cut(&[switched], false, 200).unwrap();
    assert_eq!((all.start.0, all.keys_only), (115,false));
    switched.receipt = QpcTick(105);
    assert_eq!(cut(&[switched],false,200).unwrap().start.0,110);
}
