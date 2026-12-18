//! Joint input regressions with exclusive producer watermarks in microseconds.
use super::*;
use crate::protocol::DeviceId;
#[cfg(feature="dev-log")]
use crate::capture::input::NormalizedInput;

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
        let (r,h)=joint_pair(kind);
        for other in [false,true] {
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
        }
        for sample in [r,h] {
            let mut m=joint();
            add(&mut m,sample,BASE,0,1);
            assert!(drain(&mut m,BASE+W).is_empty());
            assert_eq!(drain(&mut m,BASE+W+1).len(),1);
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
