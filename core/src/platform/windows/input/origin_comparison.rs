//! Only synthetic inputs. Compare decisions, ordered delivery, then the
//! existing non-text Gate/Stills replay on the same source records.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode { Multi, Progress, Separate, Timeline, Sequence, SequenceMulti }
const MODES: [Mode; 3] = [Mode::Multi, Mode::Progress, Mode::Separate];
const POLICIES: [Mode; 3] = [Mode::Multi, Mode::Separate, Mode::Timeline];
const DT: i64 = 18_850;
const END: i64 = 90_000;

// Times relative to T. Each turn delivers the next IPC records, followed by
// five progress marks. A single poll can contain several such turns.
#[derive(Clone, Copy)]
struct Turn {
    now: i64,
    floor: i64,
    admission: i64,
    batch_end: bool,
}
fn turn(now: i64) -> Turn {
    Turn { now, floor: now, admission: now, batch_end: true }
}

#[derive(Debug, PartialEq)]
struct Group {
    at: i64,
    correlation: Correlation,
    ids: Vec<u64>,
}

struct ResultSet {
    groups: Vec<Group>,
    decided: Vec<i64>,
    issued: Vec<i64>,
    output: Output,
    wall_first: Option<u128>,
}

fn replay(mode: Mode, events: &[(i64, InputSample)], turns: &[Turn], paced: bool) -> ResultSet {
    let (groups, decided, issued, steps, wall_first) = trace(mode, events, turns, paced);
    let output = replay_native(steps, T + END);
    assert!(output.pairs_ok);
    assert!(output.rows.windows(2).all(|p| p[0].0 <= p[1].0));
    ResultSet { groups, decided, issued, output, wall_first }
}

// Loss experiments stop before Gate. A missing Raw can leave a hook-only
// row without the visit evidence supplied by the non-text replay fixture.
fn trace(mode: Mode, events: &[(i64, InputSample)], turns: &[Turn], paced: bool)
    -> (Vec<Group>, Vec<i64>, Vec<i64>, Vec<InputStep>, Option<u128>)
{
    let mut m = match mode {
        Mode::SequenceMulti | Mode::Sequence => InputMatcher::new(),
        _ => InputMatcher::multi_baseline(),
    };
    if mode == Mode::Sequence { m.probe_split_singletons = true; }
    let mut next = 0;
    let mut decisions = vec![None; events.len()];
    let mut issued = Vec::new();
    let mut decided = Vec::new();
    let mut groups = Vec::new();
    let mut steps = Vec::new();
    let mut previous = -T;
    let end = turn(END);
    let mut wall_first = None;
    let start = Instant::now();
    for &t in turns.iter().chain(std::iter::once(&end)) {
        if paced && wall_first.is_none() {
            if let Some(wait) = Duration::from_micros(t.now as u64).checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
        assert!(t.floor <= t.now && t.admission <= t.now);
        let bound = t.floor.min(t.admission);
        assert!(bound >= previous);
        while next < events.len() && events[next].0 <= t.now {
            let (dt, sample) = &events[next];
            assert!(*dt >= previous);
            let mut packet = collected(sample.clone(), T + *dt, None);
            packet.receipt.sequence = SourceSequence(next as u64 + 1);
            let time = RecordTime { recv_t_us: SessionTimeUs(T + *dt), source_t_us: None,
                source_uncertainty_us: None, coarse: None };
            let route = (Evidence::Observed(MonitorId(1)),
                Evidence::Observed(GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) }));
            m.push(packet, AdmissionEpoch(1), time, None, |_| None, |_| route, route, |_| {}).unwrap();
            next += 1;
        }
        // OptionalHid is the last producer to certify the interval.
        for producer in Producer::ALL {
            let before = if producer == Producer::OptionalHid { t.floor } else { t.now };
            m.progress(producer, SessionTimeUs(T + before));
        }
        let advance = t.batch_end || (!matches!(mode, Mode::Multi | Mode::Sequence | Mode::SequenceMulti) && bound > previous);
        if mode == Mode::Timeline {
            m.probe_origin_timeline(SessionTimeUs(T + previous), SessionTimeUs(T + t.admission));
        }
        previous = bound;
        if !advance { continue; }
        let admission = SessionTimeUs(T + t.admission);
        while let Some(step) = m.ready(admission) {
            let InputStep::Record(row) = &step else { panic!("unexpected boundary") };
            let at = row.first.time.recv_t_us.0 - T;
            // The orphan at zero can be Hook-only. Compare the same first
            // surviving Raw across policies even when row counts differ.
            if paced && wall_first.is_none() && at >= 0 && row.first.packet.sample.producer().raw_input() {
                wall_first = Some(start.elapsed().as_micros().saturating_sub(at as u128));
            }
            assert!(at < bound);
            let id = row.first.packet.receipt.sequence.0 as usize - 1;
            let decision = decisions[id].unwrap_or(t.now);
            assert!(decision <= t.now && decision >= at);
            let ids = row.records().map(|r| r.packet.receipt.sequence.0).collect();
            groups.push(Group { at, correlation: row.correlation, ids });
            decided.push(decision - at);
            issued.push(t.now - at);
            steps.push(step);
        }
        if mode == Mode::Separate { m.probe_origin_pairs(admission); }
        for id in m.probe_origin_decided() {
            decisions[id as usize - 1].get_or_insert(t.now);
        }
    }
    assert_eq!(next, events.len());
    let mut ids: Vec<_> = groups.iter().flat_map(|g| g.ids.iter().copied()).collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=events.len() as u64).collect::<Vec<_>>(), "lost or reused input");
    assert!(groups.windows(2).all(|p| p[0].at <= p[1].at));
    (groups, decided, issued, steps, wall_first)
}

fn compare(case: &str, events: &[(i64, InputSample)], turns: &[Turn]) -> [ResultSet; 3] {
    assert!(events.windows(2).all(|p| p[0].0 <= p[1].0));
    let results = MODES.map(|mode| replay(mode, events, turns, false));
    let base = &results[0];
    for (mode, r) in MODES.into_iter().zip(&results) {
        assert_eq!(r.output.held, base.output.held, "{case} {mode:?}");
        let openings_eq = r.output.openings == base.output.openings;
        let pre = r.output.openings.iter().filter(|o| o.1 == ProvisionalInputKind::PreAction).count();
        assert!(r.groups.iter().map(|g| g.at).eq(base.groups.iter().map(|g| g.at)));
        let extra = r.issued.iter().zip(&base.issued).map(|(x,y)| x-y).max().unwrap().max(0);
        let origins: Vec<_> = r.output.rows.iter().take(r.groups.len())
            .map(|(_, row)| row["origin"].as_str().unwrap()).collect();
        eprintln!("PERF_LAST phase=origin_schedule modeled=true case={case} mode={mode:?} groups_eq={} gate_eq={} held_eq=true openings_eq={openings_eq} pre={pre} gate3=true origin={origins:?} decision_us={:?} issue_us={:?} max_added_us={extra}",
            r.groups == base.groups, r.output == base.output, r.decided, r.issued);
        assert_eq!(extra, 0, "{case} {mode:?}");
    }
    results
}

fn equivalent(a: &ResultSet, b: &ResultSet) {
    assert_eq!(a.groups, b.groups);
    assert_eq!(a.output, b.output);
}

fn check_repeat(r: &ResultSet, i: usize, matched: bool) {
    let origin = if matched { "hardware" } else { "unknown" };
    for j in i..i+2 {
        assert_eq!(r.groups[j].correlation, if matched { Correlation::Matched } else { Correlation::Ambiguous });
        assert_eq!(r.output.rows[j].1["origin"], json!(origin));
    }
}

// One wheel run with mismatching deltas. Both parts are present but the
// existing Multi guard lasts until the exclusive bound passes +19,500.
fn wheel() -> [(i64, InputSample); 2] {
    let mut raw = raw_pointer();
    raw.button_flags = 0x400;
    raw.button_data = 30;
    [(-600, InputSample::RawPointer(raw)), (-500, hook_pointer(0x20a, 60 << 16))]
}

fn repeated(c: Control, dt: i64, hook_offset: i64, blocked: bool) -> Vec<(i64, InputSample)> {
    let mut events = Vec::new();
    if blocked { events.extend(wheel()); }
    for at in [0, dt] { events.extend(pair(c, true, at, at + hook_offset)); }
    events.extend(pair(c, false, 50_000, 50_100));
    events.sort_by_key(|e| e.0);
    events
}

#[test]
fn r17_joint_origin_logged_interval_and_wheel() {
    // Raw receipts 11,366,433 and 11,385,283 us in the native log.
    // The log does not provide hook QPC or the complete IPC schedule.
    for offset in [-50i64, 0, 50] {
        let turns = [turn(1101), Turn { floor: DT+101, ..turn(19_693) },
            turn(20_001), turn(DT+W+offset.max(0)), turn(DT+W+offset.max(0)+1), turn(50_101)];
        let ordinary = compare(&format!("ordinary_{offset}"), &repeated(Control::Key, DT, offset, false), &turns);
        for r in &ordinary {
            equivalent(&ordinary[0], r);
            check_repeat(r, 0, true);
            assert_eq!(r.issued, [1101, 843, 101]);
        }
        let events = repeated(Control::Key, DT, offset, true);
        let [base, progress, separate] = compare(&format!("wheel_{offset}"), &events, &turns);
        equivalent(&base, &progress);
        check_repeat(&base, 1, false);
        check_repeat(&separate, 1, true);
        assert_eq!(base.issued[1], DT+W+offset.max(0)+1);
        assert_eq!(separate.decided, [20_601, 1101, 843, 101]);
        assert_eq!(separate.issued, [20_601, 20_001, 1151, 101]);
        assert_ne!(base.output, separate.output);
        assert_eq!(base.output.openings, separate.output.openings);
        // Same markers in one receiver poll. The second policy can only
        // help when no earlier unresolved item blocks ordered delivery.
        let mut batch = turns;
        batch[0].batch_end = false;
        let [a,b,c] = compare(&format!("one_poll_{offset}"), &repeated(Control::Key,DT,offset,false), &batch);
        check_repeat(&a, 0, false);
        equivalent(&ordinary[0], &b);
        equivalent(&b, &c);
        assert_eq!(b.issued, ordinary[0].issued);
        let [x,y,z] = compare(&format!("one_poll_wheel_{offset}"), &events, &batch);
        equivalent(&base, &x);
        equivalent(&x, &y);
        equivalent(&separate, &z);
        assert_eq!(x.output.openings, z.output.openings);
        assert_eq!(z.issued, separate.issued);
    }
}

#[test]
fn r17_joint_origin_window_batch_and_progress() {
    // Identical per-source receipts, different producer cadence and poll cuts.
    for c in [Control::Key, Control::Mouse] {
        for dt in [18_079, DT, 19_476, W, W+1] {
            let events = repeated(c, dt, 0, false);
            let first = turn(101);
            let last = [turn(dt+101), turn(dt+W+1), turn(50_101)];
            let [a,b,d] = compare(&format!("{c:?}_{dt}_poll"), &events,
                &[Turn { batch_end: false, ..first }, last[0], last[1], last[2]]);
            check_repeat(&a, 0, dt > W);
            check_repeat(&b, 0, true);
            equivalent(&b, &d);
            assert_eq!(b.issued, [101;3]);
            assert_eq!(b.issued, d.issued);
            // Without a matched hook an ambiguous mouse down has no
            // confirmed display and cannot dispatch a Stills opening.
            let has_pre = |r: &ResultSet| r.output.openings.iter()
                .any(|o| o.1 == ProvisionalInputKind::PreAction);
            assert!(has_pre(&b));
            assert_eq!(has_pre(&a), c == Control::Key || dt > W);
            let sparse = compare(&format!("{c:?}_{dt}_sparse"), &events, &last);
            for r in &sparse {
                equivalent(&a, r);
                assert_eq!(a.issued, r.issued);
            }
            assert_eq!(sparse[2].output == d.output, dt > W);
        }
    }
}

#[test]
fn r17_joint_origin_strict_bounds_and_pending_rival() {
    let events = repeated(Control::Key, DT, 0, true);
    // Equal to the first receipt is insufficient. A known second pair
    // remains a competitor even when only the first is below the bound.
    for (name, first) in [
        ("owner_equal", Turn { floor: 0, ..turn(1101) }),
        ("admission_equal", Turn { admission: 0, ..turn(1101) }),
    ] {
        let turns = [first, Turn { floor: 1, ..turn(DT+101) },
            turn(19_501), turn(DT+W), turn(DT+W+1), turn(50_101)];
        let [a,b,c] = compare(name, &events, &turns);
        equivalent(&a, &b);
        equivalent(&a, &c);
        check_repeat(&c, 1, false);
        assert_eq!(c.issued[1], DT+W+1);
        assert_eq!(c.decided, c.issued);
        // Only one microsecond more coverage, still before the rival.
        let mut earlier = turns;
        earlier[0] = Turn { floor: 1, admission: 1, ..first };
        let [x,y,z] = compare(&format!("{name}_plus_one"), &events, &earlier);
        equivalent(&x, &y);
        check_repeat(&z, 1, true);
        assert_eq!(x.output.openings, z.output.openings);
        assert_eq!(z.decided[1], 1101);
        assert_eq!(z.issued[1], 19_501);
    }
}

#[test]
fn r17_joint_origin_missing_hook_identity() {
    // Which Hook was lost matters. Never promote a lone Raw or let an
    // already queued competitor disappear from the compatibility graph.
    for missing in [0,1] {
        let mut events = repeated(Control::Key, DT, 0, true);
        events.remove(3 + 2*missing);
        let [a,b,c] = compare(&format!("lost_hook_{missing}"), &events,
            &[turn(1101),turn(DT+101),turn(19_501),turn(DT+W+1),turn(50_101)]);
        equivalent(&a, &b);
        check_repeat(&a, 1, false);
        assert_eq!(a.output.openings, c.output.openings);
        if missing == 0 {
            equivalent(&a, &c);
        } else {
            assert_eq!(c.groups[1].ids, [3,4]);
            assert_eq!(c.groups[1].correlation, Correlation::Matched);
            assert_eq!(c.groups[2].ids, [5]);
            assert_eq!(c.groups[2].correlation, Correlation::Unmatched);
            assert_eq!(c.output.rows[1].1["origin"], json!("hardware"));
            assert_eq!(c.output.rows[2].1["origin"], json!("unknown"));
        }
    }
}

#[test]
fn r17_joint_origin_ordered_latency() {
    // A matched key or button can be decided while a wheel is pending,
    // but neither policy may deliver it ahead of that wheel.
    for control in [Control::Key, Control::Mouse] {
        for reverse in [false,true] {
            let mut events = wheel().to_vec();
            let (rt,ht) = if reverse { (100,0) } else { (0,100) };
            events.extend(pair(control,true,rt,ht));
            events.extend(pair(control,false,50_000,50_100));
            events.sort_by_key(|e| e.0);
            let [a,b,c] = compare(&format!("barrier_{control:?}_{reverse}"), &events,
                &[turn(100),turn(101),turn(19_500),turn(19_501),turn(50_101)]);
            equivalent(&a, &b);
            equivalent(&a, &c);
            assert_eq!(a.issued, [20_101,19_501-rt,101]);
            assert_eq!(a.issued, b.issued);
            assert_eq!(a.issued, c.issued);
            assert_eq!(b.decided[1], 19_501-rt);
            assert_eq!(c.decided[1], 101-rt);
        }
    }
}

// Wall time to ready() for the first key. Keep IPC, Gate replay and disk
// outside the interval. Report wake jitter rather than asserting wall times.
#[test]
fn r17_joint_origin_elapsed() {
    let modes = [Mode::Multi, Mode::Progress, Mode::Separate, Mode::Timeline, Mode::Sequence, Mode::SequenceMulti];
    for (name, blocked, batch_end) in [("ordinary",false,true), ("one_poll",false,false),
                                       ("wheel",true,true)] {
        let events = repeated(Control::Key, DT, 0, blocked);
        let turns = [Turn { batch_end, ..turn(1101) }, Turn { floor: DT+101, ..turn(19_693) },
                     turn(20_001), turn(DT+W+1), turn(50_101)];
        let mut elapsed = modes.map(|_| Vec::new());
        let mut modeled = modes.map(|_| 0);
        for round in 0..9 {
            for j in 0..modes.len() {
                let i = (j+round)%modes.len();
                let r = replay(modes[i], &events, &turns, true);
                let first = if blocked { 1 } else { 0 };
                modeled[i] = r.issued[first];
                elapsed[i].push(r.wall_first.expect("missing first key"));
            }
        }
        for (i, mut us) in elapsed.into_iter().enumerate() {
            us.sort_unstable();
            eprintln!("PERF_LAST phase=origin_elapsed scope=paced_matcher case={name} mode={:?} n={} modeled_us={} p50_us={} max_us={}",
                modes[i], us.len(), modeled[i], us[us.len()/2], us.last().unwrap());
        }
    }
}

// Compare receipt identities, not just row counts or origin strings.
#[test]
fn r17_joint_origin_timeline_cadence() {
    for control in [Control::Key, Control::Mouse] {
        for blocked in [false, true] {
            for offset in [-50, 0, 50] {
                let events = repeated(control, DT, offset, blocked);
                let dense = [turn(101), turn(DT+101), turn(19_501), turn(DT+W+101), turn(50_101)];
                let mut batch = dense;
                batch[0].batch_end = false;
                let reference = replay(Mode::Separate, &events, &dense, false);
                let first = usize::from(blocked);
                check_repeat(&reference, first, true);
                for (name, schedule) in [
                    ("dense", &dense[..]), ("batch", &batch[..]), ("sparse", &dense[1..]),
                ] {
                    let [old, separate, new] = POLICIES.map(|m| replay(m, &events, schedule, false));
                    let seq = replay(Mode::SequenceMulti, &events, schedule, false);
                    equivalent(&reference, &seq);
                    assert!(seq.issued.iter().zip(&old.issued).all(|(a,b)| a <= b));
                    let expected_first = if blocked { 19_501 } else if name == "dense" { 101 } else { DT+101 };
                    assert_eq!(seq.issued[first],expected_first);
                    equivalent(&reference, &new);
                    if name == "sparse" {
                        equivalent(&old, &separate);
                        assert_eq!(old.issued, separate.issued);
                        check_repeat(&separate, first, false);
                    } else {
                        equivalent(&reference, &separate);
                        assert_eq!(separate.issued, new.issued);
                    }
                    for r in [&separate, &new] {
                        assert_eq!(old.output.held, r.output.held);
                        assert_eq!(r.issued.len(), old.issued.len());
                        assert!(r.issued.iter().zip(&old.issued).all(|(a,b)| a <= b));
                    }
                    let expected = if blocked { 19_501 } else { schedule[0].now };
                    assert_eq!(new.issued[first], expected);
                    eprintln!("PERF_LAST phase=origin_timeline control={control:?} wheel={blocked} offset_us={offset} feed={name} separate_matches_dense={} multi_us={} separate_us={} timeline_us={} sequence_us={} modeled=true",
                        separate.groups == reference.groups, old.issued[first], separate.issued[first], new.issued[first], seq.issued[first]);
                }
            }
        }
    }
}

#[test]
fn r17_joint_origin_timeline_double_click() {
    // Two actual press/release cycles, not an auto-repeat.
    let mut events = Vec::new();
    for (at, down) in [(0,true),(6_000,false),(DT,true),(DT+6_000,false)] {
        events.extend(pair(Control::Mouse, down, at, at+100));
    }
    let dense = [turn(101), turn(6_101), turn(DT+101), turn(DT+6_101), turn(50_101)];
    let reference = replay(Mode::Multi, &events, &dense, false);
    let mut batch = dense;
    for t in &mut batch[..3] { t.batch_end = false; }
    for (name,schedule) in [("dense",&dense[..]),("batch",&batch[..]),("sparse",&dense[3..])] {
        let modes = [Mode::Multi,Mode::Separate,Mode::Timeline,Mode::Sequence, Mode::SequenceMulti];
        let results = modes.map(|m| replay(m, &events, schedule, false));
        for (mode,r) in modes.into_iter().zip(&results) {
            let matched = matches!(mode,Mode::Timeline | Mode::Sequence | Mode::SequenceMulti) || name == "dense"
                || (mode == Mode::Separate && name == "batch");
            assert_eq!(r.groups.len(), 4);
            assert_eq!(r.output.held, reference.output.held);
            assert!(r.issued.iter().zip(&results[0].issued).all(|(a,b)| a <= b));
            let pre: Vec<_> = r.output.openings.iter()
                .filter(|o| o.1 == ProvisionalInputKind::PreAction).map(|o| o.0.0-T).collect();
            if matched {
                equivalent(&reference, r);
                for (i,g) in r.groups.iter().enumerate() {
                    assert_eq!(g.ids, [2*i as u64+1, 2*i as u64+2]);
                    assert_eq!(g.correlation, Correlation::Matched);
                }
                assert_eq!(pre, [0, DT]);
            } else {
                assert!(r.groups.iter().all(|g| g.correlation == Correlation::Ambiguous));
                assert!(pre.is_empty());
            }
            eprintln!("PERF_LAST phase=origin_double_click mode={mode:?} feed={name} matched={matched} pre_us={pre:?} gate3=true issue_us={:?}", r.issued);
        }
    }
}

#[test]
fn r17_joint_origin_timeline_equal_and_strict() {
    for control in [Control::Mouse, Control::Key] {
        let tied = repeated(control, 0, 0, false);
        for mode in POLICIES {
            let same = replay(mode, &tied, &[turn(1),turn(W+1),turn(50_101)], false);
            check_repeat(&same, 0, false);
        }
        let events = repeated(control, DT, 0, false);
        for first in [Turn { floor: 0, ..turn(101) }, Turn { admission: 0, ..turn(101) }] {
            // Both pairs are queued, only the first timestamp is certified.
            let turns = [first, Turn { floor: 1, ..turn(DT+101) }, turn(DT+102), turn(50_101)];
            let [old, separate, r] = POLICIES.map(|m| replay(m, &events, &turns, false));
            equivalent(&old, &separate);
            assert_eq!(old.issued, separate.issued);
            let seq = replay(Mode::SequenceMulti, &events, &turns, false);
            check_repeat(&seq, 0, true);
            assert_eq!(seq.issued,[DT+102,102,101]);
            check_repeat(&separate, 0, false);
            check_repeat(&r, 0, true);
            assert_eq!(r.issued, [DT+101,102,101]);
        }
    }
}

// Silent loss, no gap notification. Action A contributes exactly one orphan,
// B contributes both sources. Identify A by sequence, never by row number.
fn loss_events(control: Control, lost_raw: bool, skew: i64, blocked: bool) -> Vec<(i64, InputSample)> {
    let (r1,h1) = packets(control,true);
    let (r2,h2) = packets(control,true);
    let (orphan, opposite, same) = if lost_raw { (h1,r2,h2) } else { (r1,h2,r2) };
    let mut events = Vec::new();
    if blocked { events.extend(wheel()); }
    events.extend([(0,orphan),(DT+skew,opposite),(DT,same)]);
    events.sort_by_key(|e| e.0);
    events
}

fn loss_feeds() -> [(&'static str,Vec<Turn>);4] {
    let dense = vec![turn(1),turn(DT-99),turn(DT+101),turn(DT+W+101)];
    let mut batch = dense.clone();
    batch[0].batch_end = false;
    batch[1].batch_end = false;
    let mut wheel_feed = dense.clone();
    wheel_feed.insert(3,turn(19_501));
    [("sparse",dense[2..].to_vec()),("dense",dense),("batch",batch),("wheel",wheel_feed)]
}

#[test]
fn r17_joint_origin_timeline_loss_identity() {
    for (feed,turns) in loss_feeds() {
        let blocked = feed == "wheel";
        let orphan = if blocked { 3u64 } else { 1 };
        let mut errors = [0usize;3];
        let mut observations = 0;
        for control in [Control::Key, Control::Mouse] {
            for lost_raw in [false,true] {
                for skew in [-100i64,0,100] {
                    let events = loss_events(control,lost_raw,skew,blocked);
                    let results = POLICIES.map(|mode| trace(mode,&events,&turns,false));
                    observations += 1;
                    for (i,mode) in POLICIES.into_iter().enumerate() {
                        let (groups,decided,issued,_,_) = &results[i];
                        let rows = &groups[usize::from(blocked)..];
                        let wrong = rows.iter().filter(|g| g.correlation == Correlation::Matched
                            && g.ids.contains(&orphan)).count();
                        let premature = skew < 0 && match mode {
                            Mode::Multi => feed == "dense",
                            Mode::Separate => feed != "sparse",
                            Mode::Timeline => true,
                            Mode::Progress | Mode::Sequence | Mode::SequenceMulti => unreachable!(),
                        };
                        assert_eq!(wrong,usize::from(premature),"{feed} {mode:?} {control:?} lost_raw={lost_raw} skew={skew}");
                        errors[i] += wrong;
                        if premature {
                            let pair = rows.iter().find(|g| g.correlation == Correlation::Matched).unwrap();
                            assert_eq!(pair.ids, if lost_raw { [orphan+1,orphan] } else { [orphan,orphan+1] });
                            assert_eq!(rows.len(),2);
                            assert_eq!(rows[1].correlation,Correlation::Unmatched);
                        } else {
                            assert!(rows.iter().all(|g| g.correlation == Correlation::Ambiguous));
                        }
                        // Follow every surviving Raw receipt across regrouping.
                        // A faster incorrect pair counts only as a failure.
                        let mut raw_times = Vec::new();
                        for (index,(at,sample)) in events.iter().enumerate() {
                            if *at < 0 || !sample.producer().raw_input() { continue; }
                            let id = index as u64 + 1;
                            let locate = |gs: &[Group]| gs.iter().position(|g| g.ids.first() == Some(&id)).unwrap();
                            let k = locate(groups);
                            let old = locate(&results[0].0);
                            assert_eq!(groups[k].at,*at);
                            assert!(decided[k] <= issued[k]);
                            let wrong_row = premature && groups[k].correlation == Correlation::Matched;
                            let decision_at = if wrong_row {
                                if feed == "sparse" { DT+101 } else { DT-99 }
                            } else { DT+W+101 };
                            let issue_at = if blocked && wrong_row { 19_501 } else { decision_at };
                            assert_eq!(decided[k],decision_at - *at);
                            assert_eq!(issued[k],issue_at - *at);
                            if groups[k] == results[0].0[old] {
                                assert!(issued[k] <= results[0].2[old]);
                            }
                            raw_times.push((id,decided[k],issued[k]));
                        }
                        assert_eq!(raw_times.len(),if lost_raw {1} else {2});
                        eprintln!("PERF_LAST phase=origin_loss feed={feed} mode={mode:?} control={control:?} lost_raw={lost_raw} skew_us={skew} wrong={wrong} raw_id_decision_issue_us={raw_times:?} modeled=true");
                    }
                }
            }
        }
        assert_eq!(observations,12);
        eprintln!("PERF_LAST phase=origin_loss_summary feed={feed} cases={observations} multi_wrong={} separate_wrong={} timeline_wrong={}",errors[0],errors[1],errors[2]);
    }
}

// Real elapsed matcher time, relative to the first surviving scheduled Raw.
// Same paced input for each policy. Exclude IPC, Gate, disk and later rows.
#[test]
fn r17_joint_origin_loss_elapsed() {
    let modes = [Mode::Multi,Mode::Separate,Mode::Timeline,Mode::Sequence, Mode::SequenceMulti];
    for (feed,turns) in loss_feeds() {
        for control in [Control::Key,Control::Mouse] {
            for lost_raw in [false,true] {
                for skew in [-100i64,0,100] {
                    let events = loss_events(control,lost_raw,skew,feed == "wheel");
                    let orphan = if feed == "wheel" {3u64} else {1};
                    let mut elapsed = modes.map(|_| Vec::new());
                    let mut failures = modes.map(|_| 0usize);
                    for round in 0..6 {
                        for j in 0..modes.len() {
                            let i = (j+round)%modes.len();
                            let (groups,_,_,_,wall) = trace(modes[i],&events,&turns,true);
                            failures[i] += usize::from(groups.iter().any(|g|
                                g.correlation == Correlation::Matched && g.ids.contains(&orphan)));
                            elapsed[i].push(wall.expect("first surviving Raw missing"));
                        }
                    }
                    for (i,mut us) in elapsed.into_iter().enumerate() {
                        us.sort_unstable();
                        eprintln!("PERF_LAST phase=origin_loss_elapsed scope=paced_first_raw feed={feed} mode={:?} control={control:?} lost_raw={lost_raw} skew_us={skew} n={} wrong={} p50_us={} max_us={}",
                            modes[i],us.len(),failures[i],(us[2]+us[3])/2,us[5]);
                    }
                }
            }
        }
    }
}

#[test]
fn r17_joint_origin_sequence_losses() {
    for mode in [Mode::Sequence, Mode::SequenceMulti] {
        sequence_losses(mode);
    }
}

fn sequence_losses(mode: Mode) {
    for (feed,turns) in loss_feeds() {
        let blocked = feed == "wheel";
        let mut totals = [0usize; 5]; // cases, wrong, complete B, ambiguous, split B
        for control in [Control::Key,Control::Mouse] {
            for lost_raw in [false,true] {
                for skew in [-100i64,0,100] {
                    let events = loss_events(control,lost_raw,skew,blocked);
                    let orphan = if blocked {3u64} else {1};
                    let (groups,_,issued,_,_) = trace(mode,&events,&turns,false);
                    let rows = &groups[usize::from(blocked)..];
                    let matched = rows.iter().filter(|g| g.correlation == Correlation::Matched);
                    let wrong = matched.clone().filter(|g| g.ids.contains(&orphan)).count();
                    let good = matched.filter(|g| g.ids.contains(&(orphan+1)) && g.ids.contains(&(orphan+2))).count();
                    let ambiguous = rows.iter().all(|g| g.correlation == Correlation::Ambiguous);
                    let split = rows.len()==3 && rows.iter().all(|g| g.correlation == Correlation::Unmatched);
                    if mode == Mode::Sequence {
                        assert_eq!(wrong,0);
                        assert_eq!(good,usize::from(feed=="dense" && skew>=0));
                        assert_eq!(ambiguous,feed!="dense");
                        assert_eq!(split,feed=="dense" && skew<0);
                    } else {
                        // Only the dense negative-skew feed exposes A and the
                        // opposite copy of B alone before the last receipt.
                        assert_eq!(wrong, usize::from(feed=="dense" && skew<0));
                        assert!(!split);
                    }
                    totals[0]+=1;
                    totals[1]+=wrong;
                    totals[2]+=good;
                    totals[3]+=usize::from(ambiguous);
                    totals[4]+=usize::from(split);
                    let raw: Vec<_> = events.iter().enumerate().filter(|(_, (at,s))| *at>=0 && s.producer().raw_input())
                        .map(|(i,_)| issued[groups.iter().position(|g| g.ids[0] == i as u64+1).unwrap()]).collect();
                    eprintln!("PERF_LAST phase=sequence_loss mode={mode:?} feed={feed} control={control:?} lost_raw={lost_raw} skew_us={skew} wrong={wrong} good_b={good} ambiguous={ambiguous} split_b={split} raw_issue_us={raw:?}");
                }
            }
        }
        eprintln!("PERF_LAST phase=sequence_loss_summary mode={mode:?} feed={feed} cases={} wrong={} good_b={} ambiguous={} split_b={}",totals[0],totals[1],totals[2],totals[3],totals[4]);
    }
}

#[test]
fn r17_joint_origin_sequence_split_and_hidden_loss() {
    for c in [Control::Mouse,Control::Key] {
        for reverse in [false,true] {
            let mut events = pair(c,true,0,100);
            if reverse { events = pair(c,true,100,0); events.swap(0,1); }
            let cuts = [turn(1),turn(101),turn(W+101)];
            let (base,..) = trace(Mode::Multi,&events,&cuts,false);
            let (split,..) = trace(Mode::Sequence,&events,&cuts,false);
            let (whole,..) = trace(Mode::Sequence,&events,&cuts[1..],false);
            assert_eq!(base,whole);
            assert_eq!(whole.len(),1);
            assert_eq!(whole[0].correlation,Correlation::Matched);
            assert_eq!(split.len(),2);
            assert!(split.iter().all(|g| g.correlation == Correlation::Unmatched));
            // Same two receipts can mean A lost its second copy, B its first.
            // Neither the timestamps nor the channel sequence reveal this.
            let (r1,h1) = packets(c,true);
            let (r2,h2) = packets(c,true);
            let lone = if reverse {[(0,h1),(DT,r2)]} else {[(0,r1),(DT,h2)]};
            let (hidden,..) = trace(Mode::Sequence,&lone,&[turn(DT+1)],false);
            let (hybrid,..) = trace(Mode::SequenceMulti,&lone,&[turn(DT+1)],false);
            assert_eq!(hidden, hybrid);
            assert_eq!(hidden.len(),1);
            assert_eq!(hidden[0].correlation,Correlation::Matched);
            eprintln!("PERF_LAST phase=sequence_counterexample control={c:?} reverse={reverse} complete_rows=1 split_rows=2 complementary_losses_wrong=1");
        }
    }
}

#[test]
fn r17_joint_origin_sequence_repeat_and_capacity() {
    for control in [Control::Key,Control::Shift,Control::Ctrl,Control::Mouse] {
        let mut events = Vec::new();
        let mut turns = Vec::new();
        for (i,down) in [true,true,false,true,false].into_iter().enumerate() {
            let at = i as i64*4_000;
            events.extend(pair(control,down,at,at+100));
            turns.push(turn(at+101));
        }
        let dense = replay(Mode::Multi,&events,&turns,false);
        let seq = replay(Mode::SequenceMulti,&events,&turns[4..],false);
        equivalent(&dense,&seq);
        assert_eq!(seq.issued,[16_101,12_101,8_101,4_101,101]);
    }
    // Count individual source parts at the native pending limit. No Gate I/O.
    let mut events = Vec::new();
    for i in 0..512i64 {
        events.extend(pair(Control::Mouse,i%2==0,i*100,i*100+10));
    }
    let started = Instant::now();
    let (rows,_,issued,_,_) = trace(Mode::SequenceMulti,&events,&[turn(51_200)],false);
    let elapsed = started.elapsed().as_micros();
    assert_eq!(rows.len(),512);
    for (i,row) in rows.iter().enumerate() {
        assert_eq!(row.ids,[2*i as u64+1,2*i as u64+2]);
        assert_eq!(row.correlation,Correlation::Matched);
        assert_eq!(issued[i]+row.at,51_200);
    }
    eprintln!("PERF_LAST phase=sequence_capacity parts=1024 pairs=512 replay_us={elapsed}");
}

// Relative times from the native split. The first poll saw the Hook at
// +45 us. Raw was stamped +175 us and ready 1463 us after that stamp.
#[test]
fn r17_joint_origin_sequence_multi_split_175() {
    for c in [Control::Key, Control::Mouse, Control::Shift, Control::Ctrl] {
        for reverse in [false,true] {
            for down in [false,true] {
                let mut events = pair(c,down,0,175);
                if reverse { events = pair(c,down,175,0); events.swap(0,1); }
                let cuts = [turn(45), turn(1638), turn(W+176)];
                let (old,..) = trace(Mode::Sequence,&events,&cuts,false);
                assert_eq!(old.len(),2);
                let (base,_,base_us,..) = trace(Mode::Multi,&events,&cuts,false);
                let (rows,_,issued,..) = trace(Mode::SequenceMulti,&events,&cuts,false);
                assert_eq!(rows,base);
                assert_eq!(rows.len(),1);
                assert_eq!(rows[0].correlation,Correlation::Matched);
                assert_eq!(issued,base_us);
                assert_eq!(rows[0].at + issued[0],1638);
                eprintln!("PERF_LAST phase=sequence_multi_split control={c:?} hook_first={reverse} down={down} gap_us=175 old_rows=2 rows=1 issue_us={issued:?} added_us=0");
                for part in events.chunks(1) {
                    let (a,_,t,..) = trace(Mode::Multi,part,&cuts,false);
                    let (b,_,u,..) = trace(Mode::SequenceMulti,part,&cuts,false);
                    assert_eq!((a,t),(b,u));
                }
            }
        }
    }
}

#[test]
fn r17_joint_origin_sequence_multi_gate_175() {
    for control in [Control::Key,Control::Mouse,Control::Shift,Control::Ctrl] {
        for hook_first in [true,false] {
            let mut events = Vec::new();
            let mut turns = Vec::new();
            for (at,down) in [(0,true),(6_000,false),(DT,true),(DT+6_000,false)] {
                let mut edge = if hook_first { pair(control,down,at+175,at) }
                    else { pair(control,down,at,at+175) };
                if hook_first { edge.swap(0,1); }
                events.extend(edge);
                turns.extend([turn(at+45),turn(at+1638)]);
            }
            let base = replay(Mode::Multi,&events,&turns,false);
            let candidate = replay(Mode::SequenceMulti,&events,&turns,false);
            equivalent(&base,&candidate);
            assert_eq!(candidate.groups.len(),4);
            assert_eq!(candidate.issued,base.issued);
            eprintln!("PERF_LAST phase=sequence_multi_gate control={control:?} hook_first={hook_first} rows=4 gate_eq=true added_us=0");
        }
    }
}
