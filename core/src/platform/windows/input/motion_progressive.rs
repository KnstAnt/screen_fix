//! Replay native receipts through the real matcher and normalization, before INP-6.
//! Expected associations are supplied to score() only after replay.
use super::*;
use crate::{capture::input::NormalizedInput, protocol::DeviceId};

#[derive(Clone, Copy, Debug)]
enum Mode { Current, Individual, Run, Both, Cycle }
use Mode::*;
const MODES: [Mode; 4] = [Current, Individual, Run, Both];

#[derive(Clone, Copy, Debug)]
enum Event { Raw(usize, u64), Hook(usize), Press(bool, bool) }
use Event::*;

fn delta(i: usize) -> (i32, i32) {
    (i as i32 + 1, if i % 2 == 0 { -7 } else { 3 })
}

#[derive(Default, Debug, PartialEq)]
struct ResultMap {
    pairs: Vec<Option<usize>>,
    press_bound: Option<i64>,
    early_hooks: usize,
}

fn replay(mode: Mode, raw: &[(i64, u64)], hooks: &[i64], press: Option<(i64, bool)>) -> ResultMap {
    replay_cycles(mode, raw, hooks, press, &[])
}

// Test metadata models explicit helper cycles. It is not inferred from QPC,
// hook timestamps, ground truth, or the absence of a message tick.
fn replay_cycles(mode: Mode, raw: &[(i64, u64)], hooks: &[i64], press: Option<(i64, bool)>,
    cycles: &[u64]) -> ResultMap {
    assert!(cycles.is_empty() || cycles.len() == raw.len());
    let mut m = InputMatcher::new();
    m.probe_individual_expiry = matches!(mode, Individual | Both);
    m.probe_relative_run = matches!(mode, Run | Both);
    let mut events = Vec::new();
    for (i, &(t, device)) in raw.iter().enumerate() { events.push((t, Raw(i, device))); }
    for (j, &t) in hooks.iter().enumerate() { events.push((t, Hook(j))); }
    if let Some((t, key)) = press {
        events.extend([(t, Press(key, true)), (t+100, Press(key, false))]);
    }
    events.sort_by_key(|e| e.0);
    // Poll immediately after arrival and on both sides of each exclusive
    // deadline. Never enqueue the tail before the corresponding progress.
    let mut bounds: Vec<_> = events.iter().flat_map(|&(t, _)| [t+1, t+W, t+W+1]).collect();
    bounds.sort_unstable();
    bounds.dedup();
    let mut next = 0;
    let mut seen = vec![false; events.len()];
    let mut result = ResultMap { pairs: vec![None; raw.len()], ..Default::default() };
    let mut last = i64::MIN;
    // on_input publishes a cycle after draining it. Model a common
    // producer floor held by the Raw pump until the last read. A bound
    // skipped here is unavailable to BOTH implementations.
    let mut held = Vec::new();
    let mut first = 0;
    while first < cycles.len() {
        let mut end = first + 1;
        while end < cycles.len() && cycles[end] == cycles[first] { end += 1; }
        held.push((raw[first].0, raw[end-1].0));
        first = end;
    }
    for bound in bounds {
        if held.iter().any(|&(a,b)| a < bound && bound <= b) { continue; }
        while next < events.len() && events[next].0 < bound {
            let (at, kind) = events[next];
            let sample = match kind {
                Raw(i, d) => {
                    if matches!(mode, Cycle) {
                        m.probe_cycles.insert(SourceSequence(next as u64 + 1), cycles[i]);
                    }
                    let mut p = raw_pointer();
                    p.device = Some(DeviceId(d));
                    (p.x, p.y) = delta(i);
                    InputSample::RawPointer(p)
                }
                Hook(_) => hook_pointer(0x200, 0),
                Press(key, is_raw) => down(key, is_raw),
            };
            add(&mut m, sample, at, next, 1);
            next += 1;
        }
        for row in drain(&mut m, bound) {
            let at = row.first.time.recv_t_us.0;
            assert!(at >= last && at < bound);
            last = at;
            let mut hook = None;
            let mut ids = Vec::new();
            let mut buttons = 0;
            let mut sum = (0_i64, 0_i64);
            for slot in row.records() {
                let k = slot.packet.receipt.sequence.0 as usize - 1;
                assert!(!std::mem::replace(&mut seen[k], true), "duplicate {k}");
                assert_eq!(events[k].0, slot.time.recv_t_us.0);
                match events[k].1 {
                    Hook(j) => assert!(hook.replace(j).is_none()),
                    Raw(i, _) => {
                        ids.push(i);
                        let (x, y) = delta(i);
                        sum.0 += i64::from(x);
                        sum.1 += i64::from(y);
                    }
                    Press(..) => buttons += 1,
                }
            }
            if buttons != 0 {
                assert!(buttons == 2 && ids.is_empty() && hook.is_none());
                assert_eq!(row.correlation, Correlation::Matched);
                assert_eq!(at, press.unwrap().0);
                assert!(result.press_bound.replace(bound).is_none());
                continue;
            }
            if let Some(j) = hook {
                assert_eq!(at, hooks[j]);
                if ids.is_empty() && bound <= at+W { result.early_hooks += 1; }
                for &i in &ids {
                    assert_eq!(row.correlation, Correlation::Matched);
                    assert_eq!(raw[i].1, raw[ids[0]].1);
                    assert!((raw[i].0-at).abs() <= W);
                    if let Some((t, _)) = press { assert_eq!(raw[i].0 < t, at < t); }
                    result.pairs[i] = Some(j);
                }
            }
            let normalized = NormalizedInput::new(row, false, |_, _| None);
            assert_eq!(normalized.cursor_motion, hook.is_some());
            let p = normalized.pointer.unwrap();
            assert_eq!(usize::from(p.raw_packets), ids.len());
            if !ids.is_empty() { assert_eq!(p.raw_relative, Evidence::Observed(sum)); }
        }
    }
    assert!(seen.iter().all(|v| *v), "{mode:?} missing input {seen:?}");
    assert_eq!(result.press_bound.is_some(), press.is_some());
    result
}

fn score(case: &str, mode: Mode, rows: &ResultMap, truth: &[Option<usize>]) -> (usize, usize, usize, usize) {
    assert_eq!(rows.pairs.len(), truth.len());
    let (mut correct, mut wrong, mut missed, mut extra) = (0, 0, 0, 0);
    for (got, expected) in rows.pairs.iter().zip(truth) {
        match (got, expected) {
            (Some(i), Some(j)) if i == j => correct += 1,
            (Some(_), Some(_)) => wrong += 1,
            (None, Some(_)) => missed += 1,
            (Some(_), None) => extra += 1,
            _ => {}
        }
    }
    eprintln!("PERF_LAST phase=motion_stream case={case} mode={mode:?} correct={correct} wrong={wrong} missed={missed} extra={extra} early_hooks={}", rows.early_hooks);
    (correct, wrong, missed, extra)
}

#[test]
fn r17_motion_stream_125_batches() {
    let h: Vec<_> = (0..64).map(|i| BASE+i*8000).collect();
    for (case, ends) in [("4", [3,3,3,3]), ("1+3", [0,3,3,3]), ("2+2", [1,1,3,3])] {
        let r: Vec<_> = (0..64).map(|i| (h[i/4*4+ends[i%4]]+100, 1)).collect();
        let truth: Vec<_> = (0..64).map(Some).collect();
        for mode in MODES {
            let out = replay(mode, &r, &h, None);
            let (ok, wrong, _, extra) = score(case, mode, &out, &truth);
            assert_eq!((wrong, extra), (0,0));
            if case != "4" { assert_eq!(ok, 64); }
            if case == "4" && matches!(mode, Current) { assert_eq!(ok, 0); }
        }
    }
}

#[test]
fn r17_motion_stream_125_loss_identity() {
    let h = [BASE, BASE+8000, BASE+16000, BASE+24000];
    // Same delayed burst, but the first Raw is actually absent. The
    // remaining three hooks have not expired when the first one times out.
    for mode in MODES {
        let out = replay(mode, &[(h[3]+100,1);3], &h[..4], None);
        let counts = score("4_lost_first_raw", mode, &out, &[Some(1),Some(2),Some(3)]);
        // Losing the last Raw yields the same receipt stream. Expiring H0
        // does not establish that R0 was the missing packet.
        let other = score("4_lost_last_raw", mode, &out, &[Some(0),Some(1),Some(2)]);
        if matches!(mode, Individual | Both) {
            assert_eq!(other, (0,3,0,0));
            assert_eq!(counts, (3,0,0,0));
            assert_eq!(out.early_hooks, 0);
        } else {
            assert_eq!(out.early_hooks, 2);
            assert_eq!(counts, (0,0,3,0));
            assert_eq!(other, (0,0,3,0));
        }
    }
}

#[test]
fn r17_motion_stream_1000_identical_receipts() {
    let h: Vec<_> = (0..16).map(|i| BASE+3100+i*4000).collect();
    let r: Vec<_> = (0..64).map(|i| (BASE+i*1000,1)).collect();
    let merged: Vec<_> = (0..64).map(|i| Some(i/4)).collect();
    let lost: Vec<_> = (0..64).map(|i| (i%4 == 3).then_some(i/4)).collect();
    for mode in MODES {
        let out = replay(mode, &r, &h, None);
        let a = score("coalesced", mode, &out, &merged);
        let b = score("three_lost_hooks", mode, &out, &lost);
        // Same observations, different ground truths. Detect the unsafe
        // candidate explicitly even if its coalesced recall is perfect.
        if matches!(mode, Run | Both) {
            assert_eq!(a, (64,0,0,0));
            assert_eq!(b, (16,0,0,48));
        } else {
            assert_eq!(a, (16,0,48,0));
            assert_eq!(b, (16,0,0,0));
        }
    }
}

#[test]
fn r17_motion_stream_devices_and_losses() {
    for mode in MODES {
        for t in [BASE, BASE+1000] {
            let out = replay(mode, &[(BASE,1),(t,2)], &[t+100], None);
            assert_eq!(out.pairs[0], None);
        }
        for lose_raw in [false, true] {
            let mut r: Vec<_> = (0..16).map(|i| (BASE+i*4000,1)).collect();
            let mut h: Vec<_> = r.iter().map(|p| p.0+100).collect();
            let mut truth: Vec<_> = (0..16).map(Some).collect();
            let case = if lose_raw {
                r.remove(5);
                truth.remove(5);
                "loss_raw"
            } else {
                h.remove(5);
                truth[5] = None;
                for (i, v) in truth.iter_mut().enumerate().skip(6) { *v = Some(i-1); }
                "loss_hook"
            };
            let out = replay(mode, &r, &h, None);
            let counts = score(case, mode, &out, &truth);
            let extra = usize::from(!lose_raw && matches!(mode, Run | Both));
            assert_eq!(counts, (15,0,0,extra));
        }
    }
}

#[test]
fn r17_motion_stream_transition_latency() {
    for key in [false,true] {
        for (case, period) in [("batch4",8000), ("coalesced",1000)] {
            let h = if period == 8000 { vec![BASE,BASE+8000,BASE+16000,BASE+24000] }
                else { vec![BASE+3100] };
            let r: Vec<_> = (0..4).map(|i| (if period == 8000 { BASE+24100 } else { BASE+i*period },1)).collect();
            let baseline = [0,1,2,3].map(|step| {
                let t = BASE+step*period+500;
                let reference = replay(Current, &[], &[], Some((t,key))).press_bound.unwrap();
                assert_eq!(reference, t+100+1);
                (t, reference)
            });
            for mode in MODES {
                let mut worst = 0;
                for (step, &(t,reference)) in baseline.iter().enumerate() {
                    let ready = replay(mode, &r, &h, Some((t,key))).press_bound.unwrap();
                    assert_eq!(ready, reference, "{case} {mode:?} key={key} step={step}");
                    worst = worst.max(ready-t);
                }
                eprintln!("PERF_LAST phase=motion_stream_latency case={case} mode={mode:?} key={key} probes=4 max_bound_delta_us={worst} added_us=0");
            }
        }
    }
}

// At 125 Hz a timely first read precedes three later hooks. In the late
// case all four hooks precede the current message and its buffered tail.
fn cycle_trace(groups: usize, late: bool) -> (Vec<(i64,u64)>, Vec<i64>, Vec<u64>) {
    let h: Vec<_> = (0..groups*4).map(|i| BASE+i as i64*8000).collect();
    let mut r = Vec::new();
    let mut ids = Vec::new();
    for (n, group) in h.chunks_exact(4).enumerate() {
        r.push((if late { group[3]+50 } else { group[0]+100 }, 1));
        r.extend([(group[3]+100,1);3]);
        ids.extend([n as u64+1;4]);
    }
    (r,h,ids)
}

#[test]
fn r17_motion_cycle_ordinary_and_late() {
    for late in [false,true] {
        for groups in [1,16] {
            let (r,h,ids) = cycle_trace(groups, late);
            let truth: Vec<_> = (0..r.len()).map(Some).collect();
            let case = if late { "cycle_late_1+3" } else { "cycle_ordinary_1+3" };
            for mode in [Current,Cycle] {
                let out = replay_cycles(mode, &r, &h, None, &ids);
                let counts = score(case, mode, &out, &truth);
                if !late {
                    assert_eq!(out.pairs, truth);
                } else if matches!(mode, Cycle) {
                    assert_eq!((counts.1,counts.3), (0,0));
                    if groups == 1 { assert_eq!(counts, (0,0,4,0)); }
                } else if groups == 1 {
                    assert_eq!(out.pairs, [Some(3),None,None,None]);
                }
            }
        }
    }
}

#[test]
fn r17_motion_cycle_scope() {
    let (mut r,h,ids) = cycle_trace(1, true);
    let reference = replay_cycles(Current, &r, &h, None, &ids);
    // Negative control: identical observations except cycle identity.
    // The defect remains possible across independent WM_INPUT calls.
    let separate = replay_cycles(Cycle, &r, &h, None, &[1,2,2,2]);
    assert_eq!(separate.pairs, reference.pairs);
    assert_eq!(separate.pairs[0], Some(3));
    let same = replay_cycles(Cycle, &r, &h, None, &ids);
    assert_eq!(same.pairs, [None;4]);
    eprintln!("PERF_LAST phase=motion_cycle_scope separate={:?} same={:?}",separate.pairs,same.pairs);
    for p in &mut r[1..] { p.1 = 2; }
    assert_eq!(replay_cycles(Cycle,&r,&h,None,&ids), replay_cycles(Current,&r,&h,None,&ids));
    // A buffered competitor exactly at the inclusive window end can
    // veto. Never use a later packet, even when already in the slots.
    for offset in [0,1] {
        r[1..].fill((h[3]+W+offset,1));
        let out = replay_cycles(Cycle,&r,&h,None,&ids);
        eprintln!("PERF_LAST phase=motion_cycle_edge offset_us={offset} head={:?}",out.pairs[0]);
        assert_eq!(out.pairs[0], (offset == 1).then_some(3));
    }
}

#[test]
fn r17_motion_cycle_transition_latency() {
    for key in [false,true] {
        for (case,late) in [("ordinary",false),("held_cycle",false),("late",true)] {
            let (r,h,mut ids) = cycle_trace(1, late);
            // Timely first publication versus a single 24 ms blocked drain.
            if case == "ordinary" { ids[1..].fill(2); }
            if !late {
                let out = replay_cycles(Cycle,&r,&h,None,&ids);
                assert_eq!(out.pairs,[Some(0),Some(1),Some(2),Some(3)]);
            }
            let times = [BASE-500,BASE+500,BASE+8500,BASE+16500,BASE+23900,
                BASE+24025,BASE+24075,BASE+24101,BASE+24500];
            let mut max_added = i64::MIN;
            let mut max_bound = 0;
            let mut max_pump = 0;
            for t in times {
                let press = Some((t,key));
                let idle = replay(Current,&[],&[],press).press_bound.unwrap();
                assert_eq!(idle,t+100+1);
                let bound = |mode| replay_cycles(mode,&r,&h,press,&ids).press_bound.unwrap();
                let baseline = bound(Current);
                let proposed = bound(Cycle);
                max_added = max_added.max(proposed-baseline);
                max_bound = max_bound.max(proposed-t);
                max_pump = max_pump.max(baseline-idle);
                assert_eq!(proposed,baseline,"key={key} late={late} press={t}");
            }
            if case != "held_cycle" { assert_eq!(max_pump,0); }
            eprintln!("PERF_LAST phase=motion_cycle_latency case={case} key={key} late={late} probes={} max_bound_delta_us={max_bound} pump_vs_idle_us={max_pump} added_us={max_added}", times.len());
        }
    }
}
