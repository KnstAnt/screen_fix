// Drive the shipping merge with deterministic marks and synthetic released files.
use super::*;
use crate::platform::windows::video::capacity_for;

fn gaps(first: u64, n: usize) -> Packet {
    assert!(n > 0);
    let mut op = gap(first);
    for delta in 1..n as u64 { op.rows.extend(gap(first + delta).rows); }
    op
}

fn pause(m: &mut Merge) {
    let boundary = m.opened.unwrap();
    let (events, rx) = channel::channel(m.wake.clone());
    m.openings = rx;
    events.send(FramesAdmission::Closed(boundary));
    m.receive_admission();
    m.lanes[0].mark.0 = MarkTag::Closed(boundary.epoch.0, Some(boundary));
}

fn paused(m: &Merge) -> bool {
    matches!(m.lanes[0].mark.0, MarkTag::Closed(_, None))
}

pub(super) fn stop(m: &mut Merge, deadline: Instant) {
    let (events, rx) = channel::channel(m.wake.clone());
    m.openings = rx;
    let mut limits = crate::platform::windows::pipeline::DrainLimits::default();
    limits.segment = Some(deadline);
    events.send(FramesAdmission::Stopped(m.opened.unwrap(), limits));
    m.receive_admission();
}

impl Trial {
    fn budget_step(&mut self, cap: usize, peer: i64) {
        self.merge.row_budget = cap;
        self.step(peer);
        assert!(self.merge.lanes[0].held_rows() < 2 * cap);
    }
}

#[test]
fn r17_frames_budget_limits_and_fps_change() {
    for (fps, expected) in [(15, 1842), (30, 3672), (60, 7332)] {
        let cap = row_budget(fps);
        assert_eq!(cap, expected);
        let (mut t, tx) = Trial::new();
        tx.send(gaps(0, cap - 1));
        tx.send(gaps(cap as u64 - 1, cap));
        tx.send(gap((2 * cap - 1) as u64));
        drop(tx);
        t.budget_step(cap, 0);
        assert_eq!(t.merge.lanes[0].held_rows(), 2 * cap - 1);
        assert_eq!(t.merge.lanes[0].rows.depth(), 1);
        t.budget_step(cap, i64::MAX);
        assert_eq!(t.merge.lanes[0].rows.depth(), 1);
        t.budget_step(cap, i64::MAX);
        assert!(t.drained());
        assert_eq!(t.merge.published[0].slots, (2 * cap) as u64);
        println!("PERF_LAST phase=frames_budget fps={fps} cap={cap} peak={} written={}", 2 * cap - 1, t.merge.published[0].slots);
    }
    // Same attempt. Change effective format with earlier work still held.
    let (mut t, tx) = Trial::new();
    let cap = row_budget(60);
    let mut first = 0;
    for fps in [60, 15, 30, 60] {
        let n = capacity_for(fps).segment_pictures as usize;
        let (mut packet, part, path) = segment(&t.dir, first);
        let encoding = packet.media[0].summary.encoding.as_mut().unwrap();
        encoding.fps = fps;
        encoding.capacity = capacity_for(fps);
        packet.rows[0].flush_after = false;
        packet.rows.extend(gaps(first + 1, n - 1).rows);
        packet.rows.last_mut().unwrap().flush_after = true;
        let (reply, answer) = channel::channel_with_capacity(t.merge.wake.clone(), 1);
        packet.reply = Some(answer);
        tx.send(packet);
        complete((reply, part, path.clone()));
        first += n as u64;
        t.budget_step(cap, 0);
        assert!(path.exists());
        assert_eq!(t.merge.published[0].segments.last().unwrap().encoding.as_ref().unwrap().fps, fps);
        assert_eq!(t.merge.lanes[0].held_rows(), first as usize);
        println!("PERF_LAST phase=frames_budget case=format fps={fps} cap={cap} held={first}");
        assert_eq!(t.merge.lanes[0].rows.depth(), 0);
    }
    drop(tx);
    t.budget_step(cap, i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].slots, first);
}

#[test]
fn r17_frames_budget_full_reverse_pause() {
    let cap = row_budget(15);
    let (mut t, tx) = Trial::new();
    let jobs: Vec<_> = (0..4).map(|i| submit(&t, &tx, i)).collect();
    tx.send(gaps(4, cap - 4));
    pause(&mut t.merge);
    t.budget_step(cap, 0);
    assert_eq!(t.merge.lanes[0].held_rows(), cap);
    for (i, job) in jobs.into_iter().rev().enumerate() {
        t.merge.wake.take();
        let path = complete(job);
        assert!(t.merge.wake.take());
        t.budget_step(cap, 0);
        assert!(path.exists());
        assert_eq!(t.merge.published[0].segments.len(), i + 1);
        assert_eq!(paused(&t.merge), i == 3);
        assert_eq!(t.merge.published[0].slots, 0);
    }
    drop(tx);
    t.budget_step(cap, i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].encoded, 4);
    assert_eq!(t.merge.published[0].slots, cap as u64);
}

#[test]
fn r17_frames_budget_stop_and_overflow() {
    for expire in [false, true] {
        let cap = row_budget(15);
        let (mut t, tx) = Trial::new();
        let job = submit(&t, &tx, 0);
        tx.send(gaps(1, cap - 1));
        t.budget_step(cap, 0);
        let (late, abandoned, other) = submit(&t, &tx, cap as u64);
        for slot in 1..=channel::CAPACITY as u64 { tx.send(gap(cap as u64 + slot)); }
        assert!(late.is_closed());
        complete((late, abandoned, other.clone()));
        assert!(!other.exists());
        drop(tx);
        stop(&mut t.merge, Instant::now() + Duration::from_secs(if expire { 0 } else { 30 }));
        t.budget_step(cap, 0);
        assert!(t.merge.lanes[0].rows.is_closed() && !t.drained());
        assert_eq!(t.merge.lanes[0].rows.depth(), channel::CAPACITY);
        let path = complete(job);
        if expire {
            t.budget_step(cap, 0);
            assert!(t.merge.worker.attempt_failed());
            assert!(t.merge.published[0].unavailable);
            assert!(!path.exists() && path.with_extension("mp4.part").exists());
            assert_eq!(t.merge.published[0].slots, 0);
        } else {
            t.budget_step(cap, 0);
            assert!(path.exists());
            assert_eq!(t.merge.lanes[0].held_rows(), cap);
            t.budget_step(cap, i64::MAX);
            t.budget_step(cap, i64::MAX);
            assert!(t.drained());
            assert_eq!(t.merge.published[0].slots, (cap + channel::CAPACITY) as u64);
            assert_eq!(t.merge.published[0].encoded, 1);
            assert_eq!(t.merge.lanes[0].released.unwrap().2, (cap + channel::CAPACITY) as u64);
        }
    }
}

#[test]
fn r17_frames_budget_finish_evicted_at_limit() {
    let (mut t, tx) = Trial::new();
    let cap = row_budget(15);
    let (first, _file, path) = submit(&t, &tx, 0);
    tx.send(gaps(1, cap - 1));
    let next = submit(&t, &tx, cap as u64);
    drop(tx);
    let (finish, _png) = channel::channel(Default::default());
    finish.send(first);
    t.budget_step(cap, 0);
    assert_eq!(t.merge.lanes[0].rows.depth(), 1);
    t.merge.wake.take();
    for _ in 0..channel::CAPACITY {
        finish.send(channel::channel_with_capacity(Default::default(), 1).0);
    }
    assert!(t.merge.wake.take());
    t.budget_step(cap, 0);
    assert_eq!(t.merge.lanes[0].head().unwrap().slot, 1);
    assert!(!path.exists());
    let other = complete(next);
    t.budget_step(cap, 0);
    assert!(other.exists());
    t.budget_step(cap, i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].slots, cap as u64);
}

#[test]
fn r17_frames_budget_partial_live_index() {
    // Simulate an already published segment during a partial journal write.
    // Seed its media after publication so written() retains the encoded row
    // without starting a live repair worker in this fixture.
    let cap = row_budget(15);
    let (mut t, tx) = Trial::new();
    let (mut p, _part, _path) = segment(&t.dir, 0);
    p.rows.extend(gaps(1, cap - 1).rows);
    let lane = &mut t.merge.lanes[0];
    lane.current.push_back(AdmittedPacket { rows: p.rows.into_iter(), media: p.media,
        progress: None, live: None, reply: None });
    lane.pending_rows = cap;
    t.budget_step(cap, 250);
    assert_eq!(t.merge.lanes[0].pending_rows, cap - 1);
    assert_eq!(t.merge.lanes[0].current[0].media[0].index.len(), 1);
    assert_eq!(t.merge.lanes[0].held_rows(), cap);
    tx.send(gap(cap as u64));
    drop(tx);
    t.budget_step(cap, 250);
    assert_eq!(t.merge.lanes[0].rows.depth(), 1);
    t.budget_step(cap, i64::MAX);
    assert_eq!(t.merge.lanes[0].held_rows(), 0);
    t.budget_step(cap, i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].slots, cap as u64 + 1);
}

#[test]
fn r17_frames_budget_short_rotations() {
    let (mut t, tx) = Trial::new();
    let cap = row_budget(15);
    let n = channel::CAPACITY + 2;
    let mut files = Vec::new();
    for i in 0..n as u64 {
        files.push(complete(submit(&t, &tx, i)));
        t.budget_step(cap, 0);
    }
    assert!(files.iter().all(|p| p.exists()));
    assert_eq!(t.merge.published[0].slots, 0);
    drop(tx);
    t.budget_step(cap, i64::MAX);
    assert!(t.drained());
    let summary = &t.merge.published[0];
    assert_eq!(summary.encoded, n as u64);
    assert_eq!(summary.segments.len(), n);
    for path in files { assert_eq!(std::fs::read(path).unwrap(), b"released"); }
    println!("PERF_LAST phase=frames_budget case=short published_before={n} written={}", summary.encoded);
}

#[test]
fn r17_frames_budget_long_gap_stream() {
    let (mut t, tx) = Trial::new();
    let cap = row_budget(15);
    for i in 0..cap as u64 {
        tx.send(gap(i));
        t.budget_step(cap, 0);
    }
    assert_eq!(t.merge.lanes[0].held_rows(), cap);
    drop(tx);
    t.budget_step(cap, i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].slots, cap as u64);
    println!("PERF_LAST phase=frames_budget case=gaps offered={cap} written={}", t.merge.published[0].slots);
}

#[test]
fn r17_frames_budget_publish_pause_latency() {
    let cap = row_budget(15);
    for n in [1, cap - 1, cap] {
        for hold_ms in [0_u64, 20, 100] {
            let (mut t, tx) = Trial::new();
            tx.send(gaps(0, n));
            let path = complete(submit(&t, &tx, n as u64));
            pause(&mut t.merge);
            let mut publish = None;
            let mut notification = None;
            let mut written = None;
            let start = Instant::now();
            let mut step = |peer| {
                t.budget_step(cap, peer);
                if publish.is_none() && path.exists() { publish = Some(start.elapsed()); }
                if notification.is_none() && paused(&t.merge) { notification = Some(start.elapsed()); }
                if written.is_none() && t.merge.published[0].slots == n as u64 + 1 {
                    assert_eq!(t.merge.published[0].encoded, 1);
                    written = Some(start.elapsed());
                }
                (publish.is_some(), notification.is_some(), written.is_some())
            };
            if hold_ms > 0 {
                assert_eq!(step(199), (n < cap, n < cap, false));
                std::thread::sleep(Duration::from_millis(hold_ms));
            }
            let unblock = start.elapsed();
            step(i64::MAX);
            assert_eq!(step(i64::MAX), (true, true, true));
            println!("PERF_LAST phase=frames_budget scope=wall mode=shipping rows_before={n} cap={cap} hold_ms={hold_ms} unblock_us={} publish_us={} pause_us={} written_us={}",
                unblock.as_micros(), publish.unwrap().as_micros(), notification.unwrap().as_micros(), written.unwrap().as_micros());
        }
    }
}

#[test]
fn r17_frames_budget_two_second_model() {
    // Discrete events, no sleeping. Probe just before and at the release mark.
    let cap = row_budget(15);
    for n in [cap - 1, cap] {
        for lag in [1_u64, 16_667, 500_000, 2_000_000] {
            let (mut t, tx) = Trial::new();
            tx.send(gaps(0, n));
            let path = complete(submit(&t, &tx, n as u64));
            pause(&mut t.merge);
            let mut first = None;
            let mut pause_at = None;
            for (at, peer) in [(0, 199), (lag - 1, 199), (lag, i64::MAX), (lag, i64::MAX)] {
                t.budget_step(cap, peer);
                if path.exists() { first.get_or_insert(at); }
                if paused(&t.merge) { pause_at.get_or_insert(at); }
            }
            assert_eq!(first, Some(if n < cap { 0 } else { lag }));
            assert_eq!(pause_at, first);
            assert_eq!(t.merge.published[0].slots, n as u64 + 1);
            println!("PERF_LAST phase=frames_budget scope=modeled rows_before={n} cap={cap} peer_lag_us={lag} publish_us={} pause_us={}", first.unwrap(), pause_at.unwrap());
        }
    }
}
