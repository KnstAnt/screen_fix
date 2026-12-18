// Private rings avoid interference with an installed hook or another test.
use super::*;
use super::super::{HOOK_POLL_MS, MAX_BATCH};

#[test]
fn r17_collector_hook_tail_and_idle() {
    static KEY: HookRing = HookRing::new();
    static MOUSE: HookRing = HookRing::new();
    for (source, ring) in [("keyboard", &KEY), ("pointer", &MOUSE)] {
        for n in [1, MAX_BATCH - 1, MAX_BATCH, MAX_BATCH + 1, HOOK_CAPACITY] {
            for id in 1..=n { assert!(ring.push(Entry::Progress(id as i64))); }
            let mut observed = 0;
            let mut passes = 0;
            while observed < n {
                assert_eq!(backlog_timeout(HOOK_POLL_MS, &KEY, &MOUSE), 0);
                assert_eq!(backlog_timeout(0, &KEY, &MOUSE), 0);
                for _ in 0..MAX_BATCH {
                    let Some(Entry::Progress(id)) = ring.pop() else { break };
                    observed += 1;
                    assert_eq!(id, observed as i64);
                }
                passes += 1;
            }
            assert_eq!(passes, n.div_ceil(MAX_BATCH));
            assert_eq!(backlog_timeout(HOOK_POLL_MS, &KEY, &MOUSE), HOOK_POLL_MS);
            eprintln!("PERF_LAST phase=collector_hook scope=synthetic mode=shipping source={source} n={n} passes={passes} idle_ms={HOOK_POLL_MS}");
        }
    }
}

#[test]
fn r17_collector_overflow_and_stop_tail() {
    static KEY: HookRing = HookRing::new();
    static MOUSE: HookRing = HookRing::new();
    let sample = Sample::Key(HookKey { virtual_key: 65, scan_code: 30, flags: 0, message: 0x100, extra_information: 0 });
    for id in 1..=HOOK_CAPACITY + 2 { KEY.offer(id as i64, 0, None, sample); }
    for id in 1..=HOOK_CAPACITY {
        assert!(matches!(KEY.pop(), Some(Entry::Event { sequence, .. }) if sequence == id as u64));
    }
    // A producer-owned pending gap cannot be consumed by the ordinary reader.
    assert_eq!(backlog_timeout(HOOK_POLL_MS, &KEY, &MOUSE), HOOK_POLL_MS);
    assert!(matches!(KEY.gap.take(), Some(Entry::Gap { first_sequence, last_sequence, .. })
        if first_sequence == HOOK_CAPACITY as u64 + 1 && last_sequence == first_sequence + 1));
    assert!(KEY.gap.take().is_none());
}

#[test]
fn r17_collector_raw_burst_fairness() {
    static KEY: HookRing = HookRing::new();
    static MOUSE: HookRing = HookRing::new();
    let (tx, mut rx) = crate::fifo::channel_with_capacity(Default::default(), MAX_BATCH * 2);
    for id in 0..MAX_BATCH * 3 { tx.send(id); }
    let mut next = MAX_BATCH;
    for turn in 1..=8 {
        assert!(KEY.push(Entry::Progress(turn)));
        assert!(MOUSE.push(Entry::Progress(turn)));
        assert!(!rx.is_empty());
        assert_eq!(backlog_timeout(0, &KEY, &MOUSE), 0);
        for _ in 0..MAX_BATCH {
            assert_eq!(rx.try_recv().ok(), Some(next));
            tx.send(next + MAX_BATCH * 2);
            next += 1;
        }
        for ring in [&KEY, &MOUSE] {
            assert!(matches!(ring.pop(), Some(Entry::Progress(id)) if id == turn));
        }
    }
}

#[test]
fn r17_collector_mixed_tail_returns_to_idle() {
    static KEY: HookRing = HookRing::new();
    static MOUSE: HookRing = HookRing::new();
    assert_eq!(backlog_timeout(0, &KEY, &MOUSE), 0);
    for id in 0..=MAX_BATCH {
        assert!(KEY.push(Entry::Progress(id as i64)));
        assert!(MOUSE.push(Entry::Progress(id as i64)));
    }
    for _ in 0..MAX_BATCH {
        assert!(KEY.pop().is_some());
        assert!(MOUSE.pop().is_some());
    }
    assert_eq!(backlog_timeout(HOOK_POLL_MS, &KEY, &MOUSE), 0);
    assert!(KEY.pop().is_some());
    assert_eq!(backlog_timeout(HOOK_POLL_MS, &KEY, &MOUSE), 0);
    assert!(MOUSE.pop().is_some());
    assert_eq!(backlog_timeout(HOOK_POLL_MS, &KEY, &MOUSE), HOOK_POLL_MS);
}
