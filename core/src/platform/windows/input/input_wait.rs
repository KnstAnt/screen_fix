//! Synthetic exclusive watermarks, in microseconds. The window sweep only
//! changes ordinary key/button matching. Gaps and pen keep their full guard.
use super::*;
use crate::{
    capture::{input::{HeldSynchronization, NormalizedInput, PhysicalHeld, ProvisionalInputChange},
        observation::ProvisionalInputKind},
    protocol::DeviceId,
};

const WIDTHS: [i64;6] = [0,1000,2000,4000,8000,W];
const EARLY: Option<(i64,i64)> = Some((W,0));

fn matcher(policy: Option<(i64,i64)>) -> InputMatcher {
    let mut m = InputMatcher::reference();
    m.probe_wait = policy;
    m
}

fn push_pair(m: &mut InputMatcher, key: bool, raw: i64, hook: i64) {
    add(m,down(key,true),raw,0,1);
    add(m,down(key,false),hook,0,1);
}

#[test]
fn r17_wait_radius_and_singletons() {
    for key in [false,true] {
        for radius in WIDTHS {
            let mut paired = 0;
            let mut probes = 0;
            for dt in [0,100,694,1000,1001,2000,2001,4000,4001,8000,8001,W,W+1] {
                for reverse in [false,true] {
                    let mut m = matcher(Some((radius,radius)));
                    let raw = BASE + if reverse { dt } else { 0 };
                    let hook = BASE + if reverse { 0 } else { dt };
                    if reverse {
                        add(&mut m,down(key,false),hook,0,1);
                        add(&mut m,down(key,true),raw,0,1);
                    } else { push_pair(&mut m,key,raw,hook); }
                    let deadline = BASE+radius+if dt<=radius { dt } else { 0 };
                    assert!(drain(&mut m,deadline).is_empty());
                    let mut rows = drain(&mut m,deadline+1);
                    assert!(!rows.is_empty());
                    rows.extend(drain(&mut m,900_000));
                    assert_eq!(rows.iter().map(|r| r.records().count()).sum::<usize>(),2);
                    if dt<=radius {
                        assert_eq!(rows.len(),1);
                        assert_eq!(rows[0].correlation,Correlation::Matched);
                        assert_eq!(rows[0].first.time.recv_t_us.0,raw);
                        paired+=1;
                    } else {
                        assert_eq!(rows.len(),2);
                        assert!(rows.iter().all(|r| r.correlation==Correlation::Unmatched));
                    }
                    probes+=1;
                }
            }
            eprintln!("PERF_LAST phase=wait_radius key={key} radius_us={radius} probes={probes} paired={paired}");
        }
        // Zero extra hold is distinct from a zero matching radius.
        for raw in [false,true] {
            let mut m = matcher(EARLY);
            add(&mut m,down(key,raw),BASE,0,1);
            assert!(drain(&mut m,BASE+W).is_empty());
            add(&mut m,down(key,!raw),BASE+W,0,1);
            let rows = drain(&mut m,BASE+W+1);
            assert_eq!(rows.len(),1);
            assert_eq!(rows[0].correlation,Correlation::Matched);
            let mut lost = matcher(EARLY);
            add(&mut lost,down(key,raw),BASE,0,1);
            assert!(drain(&mut lost,BASE+W).is_empty());
            assert_eq!(drain(&mut lost,BASE+W+1)[0].correlation,Correlation::Unmatched);
        }
    }
}

#[test]
fn r17_wait_late_competitor_and_delivery_order() {
    for key in [false,true] {
        for second_device in [false,true] {
            for hold in WIDTHS {
                let mut changed = 0;
                for delay in [1,1000,2000,4000,8000,16000,W,W+1] {
                    let run = |policy, stepped| {
                        let mut m = matcher(policy);
                        push_pair(&mut m,key,BASE,BASE+100);
                        let mut rows = Vec::new();
                        if stepped && delay>hold {
                            rows.extend(drain(&mut m,BASE+100+hold+1));
                        }
                        let mut rival = down(key,true);
                        if second_device {
                            match &mut rival {
                                InputSample::RawPointer(p) => p.device=Some(DeviceId(2)),
                                InputSample::RawKey(k) => k.device=Some(DeviceId(2)),
                                _ => unreachable!(),
                            }
                        }
                        add(&mut m,rival,BASE+100+delay,1,1);
                        rows.extend(drain(&mut m,900_000));
                        assert_eq!(rows.iter().map(|r| r.records().count()).sum::<usize>(),3);
                        rows.into_iter().map(|r| r.correlation).collect::<Vec<_>>()
                    };
                    let reference = run(None,false);
                    assert_eq!(reference,run(None,true));
                    let candidate = Some((W,hold));
                    assert_eq!(run(candidate,false),reference);
                    let progressive = run(candidate,true);
                    if delay<=W {
                        assert_eq!(reference,[Correlation::Ambiguous;2]);
                    }
                    assert_eq!(progressive!=reference,hold<delay && delay<=W);
                    changed+=usize::from(progressive!=reference);
                }
                eprintln!("PERF_LAST phase=wait_competitor key={key} second_device={second_device} hold_us={hold} probes=8 changed={changed}");
            }
        }
    }
}

#[test]
fn r17_wait_held_repeat_preaction_and_ban() {
    let policy = FramePolicy::default();
    policy.fixture_foreground_change(SessionTimeUs(BASE));
    let view = policy.still_snapshot();
    for key in [false,true] {
        for reverse in [false,true] {
            let run = |mode| {
                let mut m = matcher(mode);
                let mut physical = PhysicalHeld::default();
                assert!(physical.synchronize(HeldSynchronization { modifiers:0, physical_buttons:0,
                    swapped:false, caps_lock:false, keys:[0;4] }).is_empty());
                let mut opened = Vec::new();
                let mut summary = Vec::new();
                for (i,pressed) in [true,true,false,true,false].into_iter().enumerate() {
                    let t = BASE-1+i as i64*40_000;
                    let raw_at = if reverse { t+1 } else { t };
                    for raw in [!reverse,reverse] {
                        let sample = match (pressed,key,raw) {
                            (true,_,_) => down(key,raw),
                            (_,true,true) => raw_key(65,0x1e,1),
                            (_,true,false) => hook_key(65,0x1e,0x80),
                            (_,false,true) => {
                                let mut p=raw_pointer(); p.button_flags=2; InputSample::RawPointer(p)
                            }
                            (_,false,false) => hook_pointer(0x202,0),
                        };
                        add_staged(&mut m,sample,if raw==reverse { t+1 } else { t },i,1,|change| {
                            let ProvisionalInputChange::Opened(obs)=change else { panic!("dropped request") };
                            if obs.kind==ProvisionalInputKind::PreAction { opened.push(obs.time.recv_t_us.0); }
                        });
                    }
                    let mut rows = drain(&mut m,t+2);
                    rows.extend(drain(&mut m,t+W+2));
                    assert_eq!(rows.len(),1);
                    let row=rows.pop().unwrap();
                    assert_eq!(row.correlation,Correlation::Matched);
                    let input=physical.observe(NormalizedInput::new(row,false,|_,_|None));
                    let at=input.receipt();
                    assert_eq!(at.0,raw_at);
                    assert_eq!(input.edge.unwrap().down,pressed);
                    if pressed { assert_eq!(input.repeat,Evidence::Observed(i==1)); }
                    if !key { assert_eq!(input.held.buttons!=0,pressed); }
                    let banned=view.bans.prohibited(AdmissionEpoch(1),Bounds {earliest:at,latest:at});
                    if i==0 { assert_eq!(banned,reverse); }
                    summary.push((at,input.repeat,input.held,input.edge,banned));
                }
                assert_eq!(opened.len(),6);
                (summary,opened)
            };
            assert_eq!(run(None),run(EARLY));
        }
    }
}

#[test]
fn r17_wait_motion_prefix_and_wheel() {
    for key in [false,true] {
        for mode in [None,EARLY] {
            let mut m=matcher(mode);
            add(&mut m,hook_pointer(0x200,0),BASE,0,1);
            add(&mut m,motion(),BASE+100,0,1);
            assert!(drain(&mut m,BASE+101).is_empty());
            add(&mut m,down(key,true),BASE+1000,1,1);
            add(&mut m,down(key,false),BASE+1100,1,1);
            assert!(drain(&mut m,BASE+1000).is_empty());
            let mut rows=drain(&mut m,BASE+1101);
            assert_eq!(rows.len(),if mode.is_some() {2} else {0});
            rows.extend(drain(&mut m,BASE+1100+W+1));
            assert_eq!(rows.len(),2);
            assert!(rows.iter().all(|r| r.correlation==Correlation::Matched));
            assert_eq!(rows[0].first.time.recv_t_us.0,BASE);
            assert_eq!(rows[1].first.time.recv_t_us.0,BASE+1000);
        }
    }
    let wheel=|| {
        let mut p=raw_pointer(); p.button_flags=0x400; p.button_data=120;
        InputSample::RawPointer(p)
    };
    for mode in [None,EARLY] {
        let mut m=matcher(mode);
        add(&mut m,wheel(),BASE,0,1);
        add(&mut m,hook_pointer(0x20a,120<<16),BASE+100,0,1);
        let mut rows=drain(&mut m,BASE+101);
        add(&mut m,wheel(),BASE+3000,1,1);
        rows.extend(drain(&mut m,900_000));
        assert_eq!(rows.iter().map(|r| r.records().count()).sum::<usize>(),3);
        eprintln!("PERF_LAST phase=wait_wheel early={} first={:?} rows={}",mode.is_some(),rows[0].correlation,rows.len());
        assert_eq!(rows[0].correlation,if mode.is_some() {Correlation::Matched} else {Correlation::Ambiguous});
    }
}

// The raw thread covers RawInput, DeviceNotifications and OptionalHid.
// "Both" is an ideal lower bound: both owners independently certify through
// the pair. A receipt by itself is never treated as another owner's progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feed { Periodic, RawOnly, Both }

fn scheduled(key: bool, mode: Option<(i64,i64)>, feed: Feed, t: i64) -> i64 {
    let mut m=matcher(mode);
    let at=t+101;
    push_pair(&mut m,key,t,t+100);
    let mut raw=(at+12499)/12500*12500;
    let mut hook=(at+11999)/12000*12000;
    let mut now=at;
    loop {
        for p in Producer::ALL {
            let from_raw=matches!(p,Producer::RawInput | Producer::OptionalHid | Producer::DeviceNotifications);
            if now==(if from_raw {raw} else {hook})
                || (now==at && (feed==Feed::Both || (feed==Feed::RawOnly && from_raw)))
            {
                m.progress(p,SessionTimeUs(now));
            }
        }
        if let Some(step)=m.ready(SessionTimeUs(now)) {
            let InputStep::Record(row)=step else {panic!("unexpected step")};
            assert_eq!(row.correlation,Correlation::Matched);
            assert_eq!(row.first.time.recv_t_us.0,t);
            assert_eq!(row.records().count(),2);
            assert!(m.ready(SessionTimeUs(now)).is_none());
            return now-t;
        }
        if raw==now {raw+=12500;}
        if hook==now {hook+=12000;}
        now=raw.min(hook);
        assert!(now-t<60000);
    }
}

#[test]
fn r17_wait_progress_and_latency() {
    for key in [false,true] {
        for feed in [Feed::Periodic,Feed::RawOnly,Feed::Both] {
            for hold in WIDTHS {
                let mut times=Vec::new();
                // One 300 ms joint period, 300 phases. No wall-clock sleeps.
                for phase in 0..300 {
                    let t=BASE+phase*1000;
                    let elapsed=scheduled(key,Some((W,hold)),feed,t);
                    let threshold=t+100+hold;
                    let raw=(threshold/12500+1)*12500;
                    let hook=(threshold/12000+1)*12000;
                    let expected=match (hold,feed) {
                        (0,Feed::Both)=>t+101,
                        (0,Feed::RawOnly)=>hook,
                        _=>raw.max(hook),
                    };
                    assert_eq!(elapsed,expected-t);
                    if hold==W {assert_eq!(elapsed,scheduled(key,None,feed,t));}
                    times.push(elapsed);
                }
                times.sort_unstable();
                eprintln!("PERF_LAST phase=wait_progress key={key} feed={feed:?} hold_us={hold} n=300 modeled_p50_us={} modeled_p95_us={} modeled_max_us={}",times[149],times[284],times[299]);
            }
        }
    }
}

#[test]
fn r17_wait_late_removal_and_admission() {
    for key in [true,false] {
        for mode in [None,EARLY] {
            let mut m=matcher(mode);
            push_pair(&mut m,key,BASE,BASE+100);
            let mut out=drain(&mut m,BASE+101);
            let at=BASE+4000;
            let receipt=collected(down(key,true),at,None).receipt;
            m.remove_device(DeviceId(1),receipt,SessionTimeUs(at));
            for p in Producer::ALL { m.progress(p,SessionTimeUs(900_000)); }
            let mut removed=0;
            while let Some(step)=m.ready(SessionTimeUs(900_000)) {
                match step {
                    InputStep::Record(row)=>out.push(row),
                    InputStep::DeviceRemoved{..}=>removed+=1,
                    _=>panic!("unexpected removal step"),
                }
            }
            assert_eq!((out.len(),removed),(1,1));
            eprintln!("PERF_LAST phase=wait_removal key={key} early={} result={:?}",mode.is_some(),out[0].correlation);
            assert_eq!(out[0].correlation,if mode.is_some(){Correlation::Matched}else{Correlation::Discontinuous});
            let mut m=matcher(mode);
            add(&mut m,down(key,true),BASE,0,1);
            add(&mut m,down(key,false),BASE+100,0,2);
            assert!(drain(&mut m,BASE+101).is_empty());
            let rows=drain(&mut m,900_000);
            assert_eq!(rows.len(),2);
            assert!(rows.iter().all(|r| r.correlation==Correlation::Unmatched));
        }
    }
}

// Wall time from first synthetic receipt to InputMatcher::ready only. Both
// sources are certified together here. No helper, IPC, publication or UI.
#[test]
fn r17_wait_elapsed_synthetic() {
    use std::time::{Duration,Instant};
    for key in [false,true] {
        for mode in [None,Some((W,2000)),EARLY] {
            let mut times=Vec::new();
            for _ in 0..9 {
                let mut m=matcher(mode);
                let start=Instant::now();
                push_pair(&mut m,key,BASE,BASE+100);
                let mut target=101;
                loop {
                    let due=Duration::from_micros(target);
                    if let Some(rest)=due.checked_sub(start.elapsed()) { std::thread::sleep(rest); }
                    let elapsed=start.elapsed().as_micros() as i64;
                    let rows=drain(&mut m,BASE+elapsed);
                    if !rows.is_empty() {
                        times.push(start.elapsed().as_micros());
                        assert_eq!(rows.len(),1);
                        assert_eq!(rows[0].correlation,Correlation::Matched);
                        assert!(elapsed>100+mode.map_or(W,|(_,hold)|hold));
                        break;
                    }
                    assert_eq!(target,101);
                    target=101+mode.map_or(W,|(_,hold)|hold) as u64;
                }
            }
            times.sort_unstable();
            eprintln!("PERF_LAST phase=wait_elapsed scope=synthetic_matcher key={key} hold_us={} n=9 p50_us={} max_us={}",mode.map_or(W,|(_,hold)|hold),times[4],times[8]);
        }
    }
}

// Both receipts are in memory. An outstanding third producer must still
// block early emission, even if Raw and the relevant hook have advanced.
#[test]
fn r17_wait_certification_and_reordered_arrival() {
    for key in [true,false] {
        for reverse in [false,true] {
            let mut m=matcher(EARLY);
            add(&mut m,down(key,reverse),BASE+100,0,1);
            let behind=if reverse {
                if key {Producer::KeyboardHook} else {Producer::PointerHook}
            } else {Producer::RawInput};
            for p in Producer::ALL {
                if p!=behind && p!=Producer::DeviceNotifications {
                    m.progress(p,SessionTimeUs(BASE+300));
                }
            }
            assert!(m.ready(SessionTimeUs(BASE+300)).is_none());
            add(&mut m,down(key,!reverse),BASE,0,1);
            m.progress(behind,SessionTimeUs(BASE+300));
            m.progress(Producer::DeviceNotifications,SessionTimeUs(BASE+100));
            assert!(m.ready(SessionTimeUs(BASE+300)).is_none());
            m.progress(Producer::DeviceNotifications,SessionTimeUs(BASE+101));
            assert!(m.ready(SessionTimeUs(BASE+100)).is_none());
            let rows=drain(&mut m,BASE+101);
            assert_eq!(rows.len(),1);
            assert_eq!(rows[0].first.time.recv_t_us.0,if reverse {BASE+100} else {BASE});
            assert_eq!(rows[0].correlation,Correlation::Matched);
        }
    }
}

fn joint() -> InputMatcher {
    let mut m=matcher(EARLY);
    m.probe_joint=true;
    m
}

#[test]
fn r17_joint_removal_and_admission() {
    for key in [false,true] {
        for dt in [50,101,4000] {
            for progressive in [false,true] {
                let mut m=InputMatcher::new();
                push_pair(&mut m,key,BASE,BASE+100);
                let mut rows=if progressive {drain(&mut m,BASE+dt)} else {Vec::new()};
                let at=BASE+dt;
                m.remove_device(DeviceId(1),collected(down(key,true),at,None).receipt,SessionTimeUs(at));
                for p in Producer::ALL {m.progress(p,SessionTimeUs(900_000));}
                let mut removed=0;
                while let Some(step)=m.ready(SessionTimeUs(900_000)) {
                    match step {
                        InputStep::Record(row)=>rows.push(row),
                        InputStep::DeviceRemoved{..}=>removed+=1,
                        _=>panic!("unexpected step"),
                    }
                }
                assert_eq!(removed,1);
                assert_eq!(rows.iter().map(|r|r.records().count()).sum::<usize>(),2);
                if dt<100 {assert!(rows.iter().all(|r|r.correlation!=Correlation::Matched));}
                else {assert_eq!(rows.len(),1); assert_eq!(rows[0].correlation,Correlation::Matched);}
                eprintln!("PERF_LAST phase=joint_remove key={key} dt={dt} progressive={progressive} first={:?}",rows[0].correlation);
            }
        }
        let mut m=InputMatcher::new();
        add(&mut m,down(key,true),BASE,0,1);
        add(&mut m,down(key,false),BASE+100,1,2);
        assert!(drain(&mut m,BASE+101).is_empty());
        assert_eq!(drain(&mut m,900_000).len(),2);
    }
}

fn joint_pair(kind:usize)->(InputSample,InputSample) {
    if kind<2 {return (down(kind==1,true),down(kind==1,false));}
    let mut p=raw_pointer();
    p.button_flags=0x400;
    p.button_data=120;
    (InputSample::RawPointer(p),hook_pointer(0x20a,120<<16))
}

#[test]
fn r17_joint_competitor_and_loss() {
    for kind in 0..3 {
        for other in [false,true] {
            let (r,h)=joint_pair(kind);
            let mut rival=r.clone();
            if other {
                match &mut rival {
                    InputSample::RawPointer(p)=>p.device=Some(DeviceId(7)),
                    InputSample::RawKey(k)=>k.device=Some(DeviceId(7)),
                    _=>unreachable!(),
                }
            }
            for early in [false,true] {
                let mut m=joint();
                add(&mut m,r.clone(),BASE,0,1);
                add(&mut m,h.clone(),BASE+100,1,1);
                let mut rows=if early {drain(&mut m,BASE+101)} else {Vec::new()};
                assert_eq!(rows.len(),usize::from(early));
                add(&mut m,rival.clone(),BASE+3000,2,1);
                rows.extend(drain(&mut m,900_000));
                let mut ids=rows.iter().flat_map(|x|x.records()).map(|s|s.packet.receipt.sequence.0).collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids,[1,2,3]);
                if early {assert_eq!(rows[0].correlation,Correlation::Matched);}
                else if kind<2 || !other {assert_eq!(rows[0].correlation,Correlation::Ambiguous);}
                eprintln!("PERF_LAST phase=joint_rival kind={kind} second_device={other} already_decided={early} first={:?} rows={}",rows[0].correlation,rows.len());
            }
            for sample in [r,h] {
                let mut m=joint();
                add(&mut m,sample,BASE,0,1);
                assert!(drain(&mut m,BASE+W).is_empty());
                assert_eq!(drain(&mut m,BASE+W+1).len(),1);
            }
        }
    }
}

#[test]
fn r17_joint_motion_load_latency() {
    for hz in [1000i64,2000,4000,8000] {
        for kind in 0..3 {
            let n=(hz/100) as usize;
            let run=|mut m:InputMatcher,event:bool| {
                let t=BASE+10_000;
                for i in 0..n {
                    let at=BASE+i as i64*(1_000_000/hz);
                    add(&mut m,hook_pointer(0x200,0),at,i*2,1);
                    add(&mut m,motion(),at+50,i*2+1,1);
                }
                let (r,h)=joint_pair(kind);
                add(&mut m,r,t,n*2,1);
                add(&mut m,h,t+100,n*2+1,1);
                let mut rows=Vec::new();
                let mut latency=None;
                for now in [t+101,120_000,125_000,132_000,137_500,144_000,150_000] {
                    for p in Producer::ALL {
                        let period=if matches!(p,Producer::KeyboardHook|Producer::PointerHook){12000}else{12500};
                        if now%period==0 || (event && now==t+101) {m.progress(p,SessionTimeUs(now));}
                    }
                    while let Some(InputStep::Record(row))=m.ready(SessionTimeUs(now)) {
                        let ids=row.records().map(|s|s.packet.receipt.sequence.0).collect::<Vec<_>>();
                        if ids.contains(&(n as u64*2+1)) {
                            assert_eq!(row.correlation,Correlation::Matched);
                            latency=Some(now-t);
                        }
                        rows.push((row.correlation,ids));
                    }
                }
                let mut ids=rows.iter().flat_map(|r|r.1.iter().copied()).collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids,(1..=n as u64*2+2).collect::<Vec<_>>());
                (rows,latency.unwrap())
            };
            let (a,x)=run(matcher(None),false);
            let (b,y)=run(joint(),false);
            let (c,z)=run(joint(),true);
            let (shipping,delay)=run(InputMatcher::new(),true);
            assert_eq!(a,shipping);
            assert_eq!(delay,101);
            assert_eq!(a,b);
            assert_eq!(a,c);
            assert_eq!(z,101);
            assert!(z<=y && y<=x);
            eprintln!("PERF_LAST phase=joint_load modeled=true hz={hz} kind={kind} baseline_us={x} early_us={y} joint_us={z} shipping_us={delay}");
        }
    }
}

#[test]
fn r17_joint_each_owner_and_admission_must_advance() {
    for kind in 0..3 {
        for lag in Producer::ALL {
            for reverse in [false,true] {
                for (waiting,mut m) in [(false,joint()),(true,InputMatcher::wheel_baseline()),(false,InputMatcher::new())] {
                    let (r,h)=joint_pair(kind);
                    let (first,last)=if reverse {(h,r)} else {(r,h)};
                    add(&mut m,first,BASE,0,1);
                    add(&mut m,last,BASE+100,1,1);
                    let at=SessionTimeUs(BASE+100);
                    let after=SessionTimeUs(BASE+101);
                    for p in Producer::ALL {m.progress(p,if p==lag {at}else{after});}
                    assert!(m.ready(after).is_none());
                    m.progress(lag,after);
                    assert!(m.ready(at).is_none());
                    let ready=if waiting && kind==2 {
                        assert!(m.ready(after).is_none());
                        let expiry=SessionTimeUs(after.0+W);
                        for p in Producer::ALL {m.progress(p,expiry);}
                        assert!(m.ready(SessionTimeUs(expiry.0-1)).is_none());
                        expiry
                    } else {after};
                    let Some(InputStep::Record(row))=m.ready(ready) else {panic!("missing certified pair")};
                    assert_eq!(row.first.time.recv_t_us.0,if reverse {BASE+100}else{BASE});
                    assert_eq!(row.correlation,Correlation::Matched);
                    assert_eq!(row.records().count(),2);
                    assert!(m.ready(ready).is_none());
                }
            }
        }
    }
}

#[cfg(feature="dev-log")]
#[path="joint_prefix.rs"]
mod joint_prefix;
